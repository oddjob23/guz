//! Compact index-only binary disk cache for extracted `64x64` premultiplied BGRA icons.
//!
//! Keeps only a tiny 24-byte-per-entry directory in RAM (~16 KB for 512 icons instead of
//! 8.4 MB of uncompressed bitmaps) and reads pixel payloads on demand from `%LocalAppData%\guz\icons.cache`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CACHE_MAGIC: &[u8; 8] = b"GUZICON1";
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

#[derive(Debug, Clone, Copy)]
struct DiskEntryMeta {
    mtime_hash: u64,
    data_offset: u64,
    width: u16,
    height: u16,
    data_len: u32,
}

/// Index-only binary cache stored at `%LocalAppData%\guz\icons.cache`.
#[derive(Debug, Default)]
pub struct IconDiskCache {
    path: Option<PathBuf>,
    reader: Option<File>,
    /// Compact on-disk directory (~24 bytes/entry; pixel payloads stay on disk until needed).
    disk_index: HashMap<u64, DiskEntryMeta>,
    /// Newly extracted icons buffered only until the next `save_if_dirty()` flush.
    pending: HashMap<u64, (u64, CachedIcon)>,
    dirty: bool,
    unsaved_inserts: usize,
}

impl IconDiskCache {
    pub fn default_path() -> Option<PathBuf> {
        crate::indexer::guz_data_dir().map(|dir| dir.join("icons.cache"))
    }

    pub fn load_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::load(path),
            None => Self::default(),
        }
    }

    /// Scans only entry headers from disk (~16 KB RAM) without loading pixel bitmaps into memory.
    pub fn load(path: PathBuf) -> Self {
        let mut cache = Self {
            path: Some(path.clone()),
            reader: None,
            disk_index: HashMap::new(),
            pending: HashMap::new(),
            dirty: false,
            unsaved_inserts: 0,
        };

        if let Ok(mut file) = File::open(&path)
            && let Some(index) = scan_cache_index(&mut file)
        {
            cache.disk_index = index;
            cache.reader = Some(file);
        }
        cache
    }

    /// Reads an icon from pending RAM writes or seeks directly using the cached file handle.
    pub fn get(&mut self, key_hash: u64, mtime_hash: u64) -> Option<CachedIcon> {
        if let Some((stored_mtime, icon)) = self.pending.get(&key_hash) {
            return (*stored_mtime == mtime_hash).then(|| icon.clone());
        }
        let meta = *self.disk_index.get(&key_hash)?;
        if meta.mtime_hash != mtime_hash {
            return None;
        }
        if self.reader.is_none() {
            let path = self.path.as_ref()?;
            self.reader = File::open(path).ok();
        }
        let file = self.reader.as_mut()?;
        file.seek(SeekFrom::Start(meta.data_offset)).ok()?;
        let mut bgra = vec![0u8; meta.data_len as usize];
        file.read_exact(&mut bgra).ok()?;
        Some(CachedIcon {
            width: meta.width as u32,
            height: meta.height as u32,
            bgra,
        })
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

        // Remove superseded on-disk slot so total count stays accurate.
        self.disk_index.remove(&key_hash);
        while self.disk_index.len() + self.pending.len() >= MAX_CACHE_ENTRIES {
            if let Some(&evict_key) = self.disk_index.keys().next() {
                self.disk_index.remove(&evict_key);
            } else if let Some(&evict_key) = self.pending.keys().next() {
                self.pending.remove(&evict_key);
            } else {
                break;
            }
        }

        self.pending.insert(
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

    /// Streams surviving on-disk icons + pending inserts to a temp file via `BufWriter`
    /// without allocating an 8.4 MB contiguous buffer, then clears `pending` from RAM.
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
        // Release cached handle before replacing the file on Windows.
        self.reader = None;
        let mut old_reader = File::open(&path).ok().map(BufReader::new);
        let mut new_index = HashMap::with_capacity(
            (self.disk_index.len() + self.pending.len()).min(MAX_CACHE_ENTRIES),
        );
        let mut copy_buf: Vec<u8> = Vec::new();

        // Collect valid surviving disk entries first so header count is exact.
        let mut disk_keys: Vec<(u64, DiskEntryMeta)> = Vec::with_capacity(self.disk_index.len());
        if old_reader.is_some() {
            for (&k, &m) in &self.disk_index {
                if !self.pending.contains_key(&k) {
                    disk_keys.push((k, m));
                }
            }
        }
        let max_from_disk = MAX_CACHE_ENTRIES.saturating_sub(self.pending.len());
        disk_keys.truncate(max_from_disk);
        let pending_count = self.pending.len().min(MAX_CACHE_ENTRIES);
        let total_count = (disk_keys.len() + pending_count).min(MAX_CACHE_ENTRIES);

        {
            let file = File::create(&tmp)?;
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            writer.write_all(CACHE_MAGIC)?;
            writer.write_all(&CACHE_VERSION.to_le_bytes())?;
            writer.write_all(&(total_count as u32).to_le_bytes())?;
            let mut offset: u64 = 16;

            if let Some(reader) = old_reader.as_mut() {
                for (key_hash, meta) in disk_keys {
                    let len = meta.data_len as usize;
                    copy_buf.resize(len, 0);
                    if reader.seek(SeekFrom::Start(meta.data_offset)).is_ok()
                        && reader.read_exact(&mut copy_buf).is_ok()
                    {
                        writer.write_all(&key_hash.to_le_bytes())?;
                        writer.write_all(&meta.mtime_hash.to_le_bytes())?;
                        writer.write_all(&meta.width.to_le_bytes())?;
                        writer.write_all(&meta.height.to_le_bytes())?;
                        writer.write_all(&meta.data_len.to_le_bytes())?;
                        let data_offset = offset + 24;
                        writer.write_all(&copy_buf)?;
                        offset = data_offset + meta.data_len as u64;
                        new_index.insert(
                            key_hash,
                            DiskEntryMeta {
                                mtime_hash: meta.mtime_hash,
                                data_offset,
                                width: meta.width,
                                height: meta.height,
                                data_len: meta.data_len,
                            },
                        );
                    }
                }
            }

            for (&key_hash, (mtime_hash, icon)) in self.pending.iter().take(pending_count) {
                let data_len = icon.bgra.len() as u32;
                let width = icon.width as u16;
                let height = icon.height as u16;
                writer.write_all(&key_hash.to_le_bytes())?;
                writer.write_all(&mtime_hash.to_le_bytes())?;
                writer.write_all(&width.to_le_bytes())?;
                writer.write_all(&height.to_le_bytes())?;
                writer.write_all(&data_len.to_le_bytes())?;
                let data_offset = offset + 24;
                writer.write_all(&icon.bgra)?;
                offset = data_offset + data_len as u64;
                new_index.insert(
                    key_hash,
                    DiskEntryMeta {
                        mtime_hash: *mtime_hash,
                        data_offset,
                        width,
                        height,
                        data_len,
                    },
                );
            }

            // Rewrite exact header count if any old entry failed to read.
            if new_index.len() != total_count {
                writer.flush()?;
                let inner = writer.get_mut();
                inner.seek(SeekFrom::Start(12))?;
                inner.write_all(&(new_index.len() as u32).to_le_bytes())?;
            }
            writer.flush()?;
            let _ = writer.get_ref().sync_data();
        }

        drop(old_reader);
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            // Reset unsaved_inserts so a transient lock does not re-trigger multi-MB flushes on every icon.
            self.unsaved_inserts = 0;
            return Err(err);
        }
        self.reader = File::open(&path).ok();
        self.disk_index = new_index;
        self.pending.clear();
        self.pending.shrink_to_fit();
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

fn scan_cache_index<R: Read + Seek>(reader: &mut R) -> Option<HashMap<u64, DiskEntryMeta>> {
    let file_len = reader.seek(SeekFrom::End(0)).ok()?;
    if file_len < 16 {
        return None;
    }
    reader.seek(SeekFrom::Start(0)).ok()?;
    let mut hdr = [0u8; 16];
    reader.read_exact(&mut hdr).ok()?;
    if &hdr[..8] != CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(hdr[8..12].try_into().ok()?);
    if version != CACHE_VERSION {
        return None;
    }
    let count = u32::from_le_bytes(hdr[12..16].try_into().ok()?) as usize;
    if count > MAX_CACHE_ENTRIES {
        return None;
    }

    let mut pos: u64 = 16;
    let mut index = HashMap::with_capacity(count);
    let mut rec = [0u8; 24];
    for _ in 0..count {
        if pos + 24 > file_len {
            return None;
        }
        reader.read_exact(&mut rec).ok()?;
        let key_hash = u64::from_le_bytes(rec[0..8].try_into().ok()?);
        let mtime_hash = u64::from_le_bytes(rec[8..16].try_into().ok()?);
        let width = u16::from_le_bytes(rec[16..18].try_into().ok()?);
        let height = u16::from_le_bytes(rec[18..20].try_into().ok()?);
        let data_len = u32::from_le_bytes(rec[20..24].try_into().ok()?);
        let data_offset = pos + 24;

        let expected = (width as usize)
            .checked_mul(height as usize)?
            .checked_mul(4)?;
        if width == 0
            || height == 0
            || (width as u32) > MAX_ICON_DIM
            || (height as u32) > MAX_ICON_DIM
            || data_len as usize != expected
            || data_offset + data_len as u64 > file_len
        {
            return None;
        }

        index.insert(
            key_hash,
            DiskEntryMeta {
                mtime_hash,
                data_offset,
                width,
                height,
                data_len,
            },
        );
        pos = data_offset + data_len as u64;
        reader.seek(SeekFrom::Start(pos)).ok()?;
    }

    if pos != file_len {
        return None;
    }
    Some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_corruption() {
        let dir = std::env::temp_dir().join(format!("guz_icon_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("icons.cache");

        let key = hash_key("C:\\Apps\\Test.exe");
        let payload = vec![1, 2, 3, 255, 0, 0, 0, 0, 10, 20, 30, 128, 4, 5, 6, 255];
        {
            let mut cache = IconDiskCache::load(path.clone());
            cache.insert(key, 42, 2, 2, payload.clone());
            cache.save_if_dirty().expect("save");
            assert!(cache.pending.is_empty());
            assert_eq!(cache.disk_index.len(), 1);
        }

        let mut reloaded = IconDiskCache::load(path.clone());
        assert_eq!(reloaded.disk_index.len(), 1);
        assert!(reloaded.pending.is_empty());
        let got = reloaded.get(key, 42).expect("hit");
        assert_eq!(got.width, 2);
        assert_eq!(got.bgra, payload);
        assert!(reloaded.get(key, 99).is_none());
        drop(reloaded);

        // Corrupt header magic must be discarded safely.
        let mut raw = fs::read(&path).unwrap();
        raw[0] = b'X';
        fs::write(&path, &raw).unwrap();
        let corrupt = IconDiskCache::load(path.clone());
        assert!(corrupt.disk_index.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
