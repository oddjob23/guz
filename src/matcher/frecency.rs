//! Time-decayed frecency tracking with atomic line-delimited persistence.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const HEADER_MAGIC: &str = "LUMA_FRECENCY_V1";
const MAX_FRECENCY_ENTRIES: usize = 4_096;

/// Per-item launch statistics used to compute time-decayed ranking boosts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrecencyEntry {
    pub launch_count: u32,
    pub last_launch_epoch_s: u64,
    pub score_ema: f32,
}

/// Compact frecency store persisted at `%LocalAppData%\luma\frecency.dat`.
#[derive(Debug, Clone, Default)]
pub struct FrecencyStore {
    entries: HashMap<String, FrecencyEntry>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl FrecencyStore {
    /// Creates an in-memory store with no backing file (useful for tests/benchmarks).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Returns `%LocalAppData%\luma\frecency.dat` when `LOCALAPPDATA` is available.
    pub fn default_path() -> Option<PathBuf> {
        crate::indexer::luma_data_dir().map(|dir| dir.join("frecency.dat"))
    }

    /// Loads frecency data from the default `%LocalAppData%\luma\frecency.dat` path.
    pub fn load_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::load(path),
            None => Self::in_memory(),
        }
    }

    /// Loads frecency data from `path`, gracefully ignoring missing or corrupt files.
    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            entries: HashMap::new(),
            path: Some(path.clone()),
            dirty: false,
        };

        let Ok(contents) = fs::read_to_string(&path) else {
            return store;
        };

        let mut lines = contents.lines();
        if lines.next().map(str::trim) != Some(HEADER_MAGIC) {
            return store;
        }

        for line in lines {
            if store.entries.len() >= MAX_FRECENCY_ENTRIES {
                break;
            }
            let mut parts = line.split('\t');
            let (Some(count_s), Some(last_s), Some(ema_s), Some(raw_id)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let (Ok(launch_count), Ok(last_launch_epoch_s), Ok(score_ema)) = (
                count_s.parse::<u32>(),
                last_s.parse::<u64>(),
                ema_s.parse::<f32>(),
            ) else {
                continue;
            };
            if !score_ema.is_finite() {
                continue;
            }
            let id = unescape_id(raw_id);
            if !id.is_empty() {
                store.entries.insert(
                    id,
                    FrecencyEntry {
                        launch_count,
                        last_launch_epoch_s,
                        score_ema,
                    },
                );
            }
        }

        store
    }

    /// Records a launch of `id` at the current wall-clock time.
    pub fn record_launch(&mut self, id: &str) {
        self.record_launch_at(id, now_epoch_s());
    }

    /// Records a launch of `id` at an explicit epoch second (deterministic for tests).
    pub fn record_launch_at(&mut self, id: &str, now_epoch_s: u64) {
        if id.is_empty() {
            return;
        }
        let entry = self.entries.entry(id.to_string()).or_default();
        entry.launch_count = entry.launch_count.saturating_add(1);
        entry.last_launch_epoch_s = now_epoch_s;
        let instant_score = 120.0 + (1.0 + entry.launch_count as f32).ln() * 15.0;
        entry.score_ema = if entry.score_ema <= 0.0 {
            instant_score
        } else {
            entry.score_ema * 0.7 + instant_score * 0.3
        };
        self.dirty = true;
    }

    /// Returns the time-decayed frecency boost for `id` right now.
    pub fn boost(&self, id: &str) -> f32 {
        self.boost_at(id, now_epoch_s())
    }

    /// Returns `exp(-Δt_hours / 72.0) * 120.0 + ln(1.0 + count) * 15.0`.
    #[inline]
    pub fn boost_at(&self, id: &str, now_epoch_s: u64) -> f32 {
        let Some(entry) = self.entries.get(id) else {
            return 0.0;
        };
        let dt_hours = now_epoch_s.saturating_sub(entry.last_launch_epoch_s) as f32 / 3600.0;
        (-dt_hours / 72.0).exp() * 120.0 + (1.0 + entry.launch_count as f32).ln() * 15.0
    }

    /// Returns raw statistics for `id`, if recorded.
    pub fn entry(&self, id: &str) -> Option<&FrecencyEntry> {
        self.entries.get(id)
    }

    /// Returns the number of tracked items.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Atomically writes the store if modified since the last load/save.
    pub fn save_if_dirty(&mut self) -> io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.save()
    }

    /// Atomically writes the store via a sibling `.tmp` file + rename.
    pub fn save(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            return Ok(());
        };
        save_to_path(&path, &self.entries)?;
        self.dirty = false;
        Ok(())
    }
}

fn save_to_path(path: &Path, entries: &HashMap<String, FrecencyEntry>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = path.with_extension("dat.tmp");
    let mut items: Vec<(&String, &FrecencyEntry)> = entries.iter().collect();
    items.sort_unstable_by(|a, b| b.1.last_launch_epoch_s.cmp(&a.1.last_launch_epoch_s));
    items.truncate(MAX_FRECENCY_ENTRIES);

    {
        let mut file = File::create(&tmp_path)?;
        writeln!(file, "{HEADER_MAGIC}")?;
        for (id, e) in items {
            writeln!(
                file,
                "{}\t{}\t{:.4}\t{}",
                e.launch_count,
                e.last_launch_epoch_s,
                e.score_ema,
                escape_id(id)
            )?;
        }
        file.flush()?;
        let _ = file.sync_data();
    }

    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn escape_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for ch in id.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[inline]
pub(crate) fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frecency_decay_and_frequency() {
        let mut store = FrecencyStore::in_memory();
        let t0 = 1_700_000_000u64;
        store.record_launch_at("app:a", t0);
        let fresh = store.boost_at("app:a", t0);
        let later = store.boost_at("app:a", t0 + 72 * 3600);
        assert!(fresh > later);
        assert!((fresh - (120.0 + 2.0f32.ln() * 15.0)).abs() < 0.01);
        assert!((later - ((-1.0f32).exp() * 120.0 + 2.0f32.ln() * 15.0)).abs() < 0.01);
    }

    #[test]
    fn escape_roundtrip() {
        let raw = "lnk:c:\\apps\\my\tapp\nname";
        assert_eq!(unescape_id(&escape_id(raw)), raw);
    }
}
