//! Time-decayed frecency, prefix-to-target memory, context prediction, and query history
//! with atomic line-delimited persistence (`GUZ_FRECENCY_V2`, backwards-compatible with V1).
//!
//! Prefix and context tables use compact `Vec` storage instead of extra `HashMap`
//! instantiations to keep binary size minimal while staying sub-microsecond per query.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const HEADER_MAGIC_V1: &str = "GUZ_FRECENCY_V1";
const HEADER_MAGIC_V2: &str = "GUZ_FRECENCY_V2";
const MAX_FRECENCY_ENTRIES: usize = 4_096;
const MAX_PREFIX_ENTRIES: usize = 256;
const MAX_PREFIX_CHARS: usize = 16;
const MAX_CONTEXT_ROWS: usize = 512;
const MAX_QUERY_HISTORY: usize = 64;

const CTX_FG_APP: u8 = 0;
const CTX_TIME_BUCKET: u8 = 1;
const CTX_SEQUENCE: u8 = 2;

/// Per-item launch statistics used to compute time-decayed ranking boosts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrecencyEntry {
    pub launch_count: u32,
    pub last_launch_epoch_s: u64,
    pub score_ema: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PrefixRow {
    prefix: String,
    item_id: String,
    count: u32,
    last_epoch_s: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ContextRow {
    kind: u8,
    key: String,
    item_id: String,
    count: u32,
    last_epoch_s: u64,
}

/// Recent successful query recorded for inline ghost-text autofill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryHistoryEntry {
    pub query: String,
    pub count: u32,
    pub last_epoch_s: u64,
}

/// Zero-allocation context snapshot passed into ranking and interaction recording.
#[derive(Debug, Clone, Copy, Default)]
pub struct PredictionContext<'a> {
    pub fg_app: Option<&'a str>,
    pub prev_item_id: Option<&'a str>,
    pub time_bucket: u8,
}

/// Maps an epoch timestamp into 4 stable 6-hour daily rhythm buckets (`0..=3`).
#[inline]
pub const fn time_bucket(epoch_s: u64) -> u8 {
    (((epoch_s / 3600) % 24) / 6) as u8
}

/// Pre-resolved per-query boost table (typically 0 to 16 entries, L1-cache hot).
pub struct ContextScorer<'a> {
    boosts: Vec<(&'a str, f32)>,
}

impl<'a> ContextScorer<'a> {
    /// Returns the combined prefix-memory + context affinity boost for `id` with zero allocations.
    #[inline]
    pub fn extra_boost(&self, id: &str) -> f32 {
        for &(target, val) in &self.boosts {
            if target == id {
                return val;
            }
        }
        0.0
    }

    #[inline]
    fn add_boost(&mut self, id: &'a str, delta: f32) {
        if delta <= 0.0 {
            return;
        }
        for (target, val) in &mut self.boosts {
            if *target == id {
                *val += delta;
                return;
            }
        }
        self.boosts.push((id, delta));
    }
}

/// Compact frecency & habit-prediction store persisted at `%LocalAppData%\guz\frecency.dat`.
#[derive(Debug, Clone, Default)]
pub struct FrecencyStore {
    entries: HashMap<String, FrecencyEntry>,
    prefix_rows: Vec<PrefixRow>,
    context_rows: Vec<ContextRow>,
    query_history: Vec<QueryHistoryEntry>,
    path: Option<PathBuf>,
    dirty: bool,
}

impl FrecencyStore {
    /// Creates an in-memory store with no backing file (useful for tests/benchmarks).
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Returns `%LocalAppData%\guz\frecency.dat` when `LOCALAPPDATA` is available.
    pub fn default_path() -> Option<PathBuf> {
        crate::indexer::guz_data_dir().map(|dir| dir.join("frecency.dat"))
    }

    /// Loads frecency & prediction data from `%LocalAppData%\guz\frecency.dat`.
    pub fn load_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::load(path),
            None => Self::in_memory(),
        }
    }

    /// Loads V1 or V2 frecency data from `path`, gracefully ignoring missing or corrupt files.
    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path.clone()),
            ..Self::default()
        };

        let Ok(contents) = fs::read_to_string(&path) else {
            return store;
        };

        let mut lines = contents.lines();
        let Some(header) = lines.next().map(str::trim) else {
            return store;
        };

        if header == HEADER_MAGIC_V1 {
            for line in lines {
                if store.entries.len() >= MAX_FRECENCY_ENTRIES {
                    break;
                }
                parse_launch_fields(line, &mut store.entries);
            }
            return store;
        }

        if header != HEADER_MAGIC_V2 {
            return store;
        }

        for line in lines {
            let Some((tag, rest)) = line.split_once('\t') else {
                continue;
            };
            match tag {
                "L" => {
                    if store.entries.len() < MAX_FRECENCY_ENTRIES {
                        parse_launch_fields(rest, &mut store.entries);
                    }
                }
                "P" => {
                    if store.prefix_rows.len() >= MAX_PREFIX_ENTRIES {
                        continue;
                    }
                    let mut p = rest.split('\t');
                    if let (Some(c), Some(t), Some(raw_pref), Some(raw_id)) =
                        (p.next(), p.next(), p.next(), p.next())
                        && let (Ok(count), Ok(last_epoch_s)) =
                            (c.parse::<u32>(), t.parse::<u64>())
                    {
                        let prefix = unescape_id(raw_pref);
                        let item_id = unescape_id(raw_id);
                        if !prefix.is_empty() && !item_id.is_empty() {
                            store.prefix_rows.push(PrefixRow {
                                prefix,
                                item_id,
                                count,
                                last_epoch_s,
                            });
                        }
                    }
                }
                "A" | "T" | "S" => {
                    if store.context_rows.len() >= MAX_CONTEXT_ROWS {
                        continue;
                    }
                    let kind = match tag {
                        "A" => CTX_FG_APP,
                        "T" => CTX_TIME_BUCKET,
                        _ => CTX_SEQUENCE,
                    };
                    let mut p = rest.split('\t');
                    if let (Some(c), Some(t), Some(raw_key), Some(raw_id)) =
                        (p.next(), p.next(), p.next(), p.next())
                        && let (Ok(count), Ok(last_epoch_s)) =
                            (c.parse::<u32>(), t.parse::<u64>())
                    {
                        let key = unescape_id(raw_key);
                        let item_id = unescape_id(raw_id);
                        if !key.is_empty() && !item_id.is_empty() {
                            store.context_rows.push(ContextRow {
                                kind,
                                key,
                                item_id,
                                count,
                                last_epoch_s,
                            });
                        }
                    }
                }
                "Q" => {
                    if store.query_history.len() >= MAX_QUERY_HISTORY {
                        continue;
                    }
                    let mut p = rest.split('\t');
                    if let (Some(c), Some(t), Some(raw_q)) = (p.next(), p.next(), p.next())
                        && let (Ok(count), Ok(last_epoch_s)) =
                            (c.parse::<u32>(), t.parse::<u64>())
                    {
                        let query = unescape_id(raw_q);
                        if !query.is_empty() {
                            store.query_history.push(QueryHistoryEntry {
                                query,
                                count,
                                last_epoch_s,
                            });
                        }
                    }
                }
                _ => {}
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

    /// Records a full user interaction: frecency + prefix memory + context affinity + query history.
    pub fn record_interaction(&mut self, id: &str, query: &str, ctx: &PredictionContext<'_>) {
        self.record_interaction_at(id, query, ctx, now_epoch_s());
    }

    /// Deterministic version of `record_interaction` for unit tests.
    pub fn record_interaction_at(
        &mut self,
        id: &str,
        query: &str,
        ctx: &PredictionContext<'_>,
        now_s: u64,
    ) {
        if id.is_empty() {
            return;
        }
        self.record_launch_at(id, now_s);

        let trimmed = query.trim();
        if !trimmed.is_empty() {
            // 1. Learn prefix-to-target memory for every typed prefix (1..=16 chars).
            let lower = trimmed.to_lowercase();
            for (char_idx, (byte_idx, ch)) in lower.char_indices().enumerate() {
                if char_idx >= MAX_PREFIX_CHARS {
                    break;
                }
                let pref = &lower[..byte_idx + ch.len_utf8()];
                if let Some(existing) = self.prefix_rows.iter_mut().find(|r| r.prefix == pref) {
                    if existing.item_id == id {
                        existing.count = existing.count.saturating_add(1);
                        existing.last_epoch_s = now_s;
                    } else if existing.count <= 1
                        || now_s.saturating_sub(existing.last_epoch_s) > 7 * 86_400
                    {
                        existing.item_id.clear();
                        existing.item_id.push_str(id);
                        existing.count = 1;
                        existing.last_epoch_s = now_s;
                    } else {
                        existing.count = existing.count.saturating_sub(1);
                    }
                } else {
                    if self.prefix_rows.len() >= MAX_PREFIX_ENTRIES
                        && let Some((oldest_idx, _)) = self
                            .prefix_rows
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, r)| r.last_epoch_s)
                    {
                        self.prefix_rows.swap_remove(oldest_idx);
                    }
                    self.prefix_rows.push(PrefixRow {
                        prefix: pref.to_string(),
                        item_id: id.to_string(),
                        count: 1,
                        last_epoch_s: now_s,
                    });
                }
            }

            // 2. Record query history for non-trivial queries (2..=48 chars).
            let char_count = trimmed.chars().count();
            if (2..=48).contains(&char_count) {
                if let Some(existing) = self
                    .query_history
                    .iter_mut()
                    .find(|q| q.query.eq_ignore_ascii_case(trimmed))
                {
                    existing.query.clear();
                    existing.query.push_str(trimmed);
                    existing.count = existing.count.saturating_add(1);
                    existing.last_epoch_s = now_s;
                } else {
                    if self.query_history.len() >= MAX_QUERY_HISTORY
                        && let Some((oldest_idx, _)) = self
                            .query_history
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, q)| q.last_epoch_s)
                    {
                        self.query_history.swap_remove(oldest_idx);
                    }
                    self.query_history.push(QueryHistoryEntry {
                        query: trimmed.to_string(),
                        count: 1,
                        last_epoch_s: now_s,
                    });
                }
            }
        }

        // 3. Active foreground app, time-of-day, and sequence bigram affinity.
        if let Some(fg) = ctx.fg_app
            && !fg.is_empty()
        {
            self.bump_context(CTX_FG_APP, fg, id, now_s);
        }
        let tb_key = time_bucket_key(ctx.time_bucket);
        self.bump_context(CTX_TIME_BUCKET, tb_key, id, now_s);
        if let Some(prev) = ctx.prev_item_id
            && !prev.is_empty()
            && prev != id
        {
            self.bump_context(CTX_SEQUENCE, prev, id, now_s);
        }

        self.dirty = true;
    }

    fn bump_context(&mut self, kind: u8, key: &str, item_id: &str, now_s: u64) {
        if let Some(row) = self
            .context_rows
            .iter_mut()
            .find(|r| r.kind == kind && r.key == key && r.item_id == item_id)
        {
            row.count = row.count.saturating_add(1);
            row.last_epoch_s = now_s;
            return;
        }
        if self.context_rows.len() >= MAX_CONTEXT_ROWS
            && let Some((oldest_idx, _)) = self
                .context_rows
                .iter()
                .enumerate()
                .min_by_key(|(_, r)| r.last_epoch_s)
        {
            self.context_rows.swap_remove(oldest_idx);
        }
        self.context_rows.push(ContextRow {
            kind,
            key: key.to_string(),
            item_id: item_id.to_string(),
            count: 1,
            last_epoch_s: now_s,
        });
    }

    /// Pre-resolves active prefix & context boosts ONCE per query for L1-hot scoring.
    pub fn context_scorer<'a>(
        &'a self,
        query_lower: &str,
        ctx: &PredictionContext<'_>,
        now_s: u64,
    ) -> ContextScorer<'a> {
        let mut scorer = ContextScorer {
            boosts: Vec::with_capacity(8),
        };

        if !query_lower.is_empty()
            && let Some(pm) = self.prefix_rows.iter().find(|r| r.prefix == query_lower)
        {
            let dt_days = now_s.saturating_sub(pm.last_epoch_s) as f32 / 86_400.0;
            let boost = (-dt_days / 14.0).exp() * 440.0 + (1.0 + pm.count as f32).ln() * 45.0;
            scorer.add_boost(&pm.item_id, boost);
        }

        let tb_key = time_bucket_key(ctx.time_bucket);
        for row in &self.context_rows {
            let delta = match row.kind {
                CTX_FG_APP if ctx.fg_app == Some(row.key.as_str()) => {
                    let dt = now_s.saturating_sub(row.last_epoch_s) as f32 / 86_400.0;
                    ((-dt / 14.0).exp() * 110.0 + (1.0 + row.count as f32).ln() * 18.0).min(150.0)
                }
                CTX_TIME_BUCKET if row.key == tb_key => {
                    let dt = now_s.saturating_sub(row.last_epoch_s) as f32 / 86_400.0;
                    ((-dt / 21.0).exp() * 55.0 + (1.0 + row.count as f32).ln() * 10.0).min(75.0)
                }
                CTX_SEQUENCE if ctx.prev_item_id == Some(row.key.as_str()) => {
                    let dt = now_s.saturating_sub(row.last_epoch_s) as f32 / 86_400.0;
                    ((-dt / 14.0).exp() * 90.0 + (1.0 + row.count as f32).ln() * 14.0).min(115.0)
                }
                _ => 0.0,
            };
            if delta > 0.0 {
                scorer.add_boost(&row.item_id, delta);
            }
        }

        scorer
    }

    /// Returns combined frecency + prefix memory + context affinity boost for `id`.
    #[inline]
    pub fn prediction_boost_at(
        &self,
        id: &str,
        query_lower: &str,
        ctx: &PredictionContext<'_>,
        now_s: u64,
    ) -> f32 {
        self.boost_at(id, now_s) + self.context_scorer(query_lower, ctx, now_s).extra_boost(id)
    }

    /// Returns the remaining suffix of the best-ranked recent query that starts with `typed`.
    pub fn suggest_history_suffix(&self, typed: &str) -> Option<String> {
        if typed.is_empty() || self.query_history.is_empty() {
            return None;
        }
        let now_s = now_epoch_s();
        let mut best: Option<(f32, &str)> = None;
        for entry in &self.query_history {
            if let Some(suffix) = case_insensitive_suffix(&entry.query, typed) {
                let dt_days = now_s.saturating_sub(entry.last_epoch_s) as f32 / 86_400.0;
                let score = (-dt_days / 14.0).exp() * 100.0 + (1.0 + entry.count as f32).ln() * 20.0;
                if best.map(|(s, _)| score > s).unwrap_or(true) {
                    best = Some((score, suffix));
                }
            }
        }
        best.map(|(_, s)| s.to_string())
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
        self.entries.is_empty() && self.prefix_rows.is_empty() && self.context_rows.is_empty()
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
        save_to_path(&path, self)?;
        self.dirty = false;
        Ok(())
    }
}

#[inline]
const fn time_bucket_key(bucket: u8) -> &'static str {
    match bucket & 3 {
        0 => "0",
        1 => "1",
        2 => "2",
        _ => "3",
    }
}

/// Returns the non-empty suffix of `candidate` if it starts case-insensitively with `typed`.
/// Safe across arbitrary Unicode case-folding lengths without risking UTF-8 slice panics.
pub fn case_insensitive_suffix<'a>(candidate: &'a str, typed: &str) -> Option<&'a str> {
    if typed.is_empty() || candidate.len() <= typed.len() {
        return None;
    }
    let mut cand_chars = candidate.char_indices();
    for t_ch in typed.chars() {
        let (_, c_ch) = cand_chars.next()?;
        if !c_ch.to_lowercase().eq(t_ch.to_lowercase()) {
            return None;
        }
    }
    let (next_byte, _) = cand_chars.next()?;
    let suffix = &candidate[next_byte..];
    if suffix.is_empty() {
        None
    } else {
        Some(suffix)
    }
}

fn parse_launch_fields(line: &str, entries: &mut HashMap<String, FrecencyEntry>) {
    let mut parts = line.split('\t');
    let (Some(count_s), Some(last_s), Some(ema_s), Some(raw_id)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return;
    };
    let (Ok(launch_count), Ok(last_launch_epoch_s), Ok(score_ema)) = (
        count_s.parse::<u32>(),
        last_s.parse::<u64>(),
        ema_s.parse::<f32>(),
    ) else {
        return;
    };
    if !score_ema.is_finite() {
        return;
    }
    let id = unescape_id(raw_id);
    if !id.is_empty() {
        entries.insert(
            id,
            FrecencyEntry {
                launch_count,
                last_launch_epoch_s,
                score_ema,
            },
        );
    }
}

fn save_to_path(path: &Path, store: &FrecencyStore) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let tmp_path = path.with_extension("dat.tmp");
    let mut launches: Vec<(&String, &FrecencyEntry)> = store.entries.iter().collect();
    launches.sort_unstable_by(|a, b| b.1.last_launch_epoch_s.cmp(&a.1.last_launch_epoch_s));
    launches.truncate(MAX_FRECENCY_ENTRIES);

    {
        let mut file = File::create(&tmp_path)?;
        writeln!(file, "{HEADER_MAGIC_V2}")?;
        for (id, e) in launches {
            writeln!(
                file,
                "L\t{}\t{}\t{:.4}\t{}",
                e.launch_count,
                e.last_launch_epoch_s,
                e.score_ema,
                escape_id(id)
            )?;
        }
        for pm in &store.prefix_rows {
            writeln!(
                file,
                "P\t{}\t{}\t{}\t{}",
                pm.count,
                pm.last_epoch_s,
                escape_id(&pm.prefix),
                escape_id(&pm.item_id)
            )?;
        }
        for row in &store.context_rows {
            let tag = match row.kind {
                CTX_FG_APP => "A",
                CTX_TIME_BUCKET => "T",
                _ => "S",
            };
            writeln!(
                file,
                "{tag}\t{}\t{}\t{}\t{}",
                row.count,
                row.last_epoch_s,
                escape_id(&row.key),
                escape_id(&row.item_id)
            )?;
        }
        for q in &store.query_history {
            writeln!(
                file,
                "Q\t{}\t{}\t{}",
                q.count,
                q.last_epoch_s,
                escape_id(&q.query)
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
    fn prefix_memory_and_context_boost_promote_preferred_item() {
        let mut store = FrecencyStore::in_memory();
        let t0 = 1_700_000_000u64;
        let ctx_code = PredictionContext {
            fg_app: Some("code.exe"),
            prev_item_id: Some("app:git"),
            time_bucket: time_bucket(t0),
        };
        store.record_interaction_at("app:cursor", "cu", &ctx_code, t0);
        store.record_interaction_at("app:cursor", "cu", &ctx_code, t0 + 10);

        let boost_cursor = store.prediction_boost_at("app:cursor", "c", &ctx_code, t0 + 20);
        let boost_calc = store.prediction_boost_at("app:calc", "c", &ctx_code, t0 + 20);
        assert!(boost_cursor > boost_calc + 500.0);

        // Switching habit to another item for prefix "c" adapts cleanly after 2 launches.
        store.record_interaction_at("app:calc", "c", &ctx_code, t0 + 30);
        store.record_interaction_at("app:calc", "c", &ctx_code, t0 + 40);
        assert_eq!(
            store
                .prefix_rows
                .iter()
                .find(|r| r.prefix == "c")
                .unwrap()
                .item_id,
            "app:calc"
        );
    }

    #[test]
    fn v2_roundtrip_and_v1_compat() {
        let tmp = std::env::temp_dir().join(format!(
            "guz_frecency_test_{}.dat",
            std::process::id()
        ));
        let t0 = now_epoch_s();
        let ctx = PredictionContext {
            fg_app: Some("brave.exe"),
            prev_item_id: Some("app:code"),
            time_bucket: 2,
        };
        let mut store = FrecencyStore::load(tmp.clone());
        store.record_interaction_at("app:terminal", "wt", &ctx, t0);
        store.save().unwrap();

        let loaded = FrecencyStore::load(tmp.clone());
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded
                .prefix_rows
                .iter()
                .find(|r| r.prefix == "w")
                .unwrap()
                .item_id,
            "app:terminal"
        );
        assert_eq!(loaded.suggest_history_suffix("w").as_deref(), Some("t"));
        assert!(loaded.prediction_boost_at("app:terminal", "w", &ctx, t0) > 600.0);

        // Verify legacy V1 files still parse cleanly.
        fs::write(&tmp, format!("{HEADER_MAGIC_V1}\n3\t{t0}\t140.0\tapp:legacy\n")).unwrap();
        let v1 = FrecencyStore::load(tmp.clone());
        assert_eq!(v1.entry("app:legacy").unwrap().launch_count, 3);
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn case_insensitive_suffix_handles_ascii_and_unicode() {
        assert_eq!(case_insensitive_suffix("Chrome", "ch"), Some("rome"));
        assert_eq!(case_insensitive_suffix("Chrome", "chrome"), None);
        assert_eq!(case_insensitive_suffix("Überblick", "üb"), Some("erblick"));
        assert_eq!(case_insensitive_suffix("Brave", "zz"), None);
    }

    #[test]
    fn escape_roundtrip() {
        let raw = "lnk:c:\\apps\\my\tapp\nname";
        assert_eq!(unescape_id(&escape_id(raw)), raw);
    }
}
