//! Allocation-conscious fuzzy matcher powered by `nucleo-matcher`.

pub mod frecency;

use std::cmp::Ordering;

use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::core::{
    ActionItem, ActionKind, AppEntry, AppKind, BuiltinIcon, Category, IconRef, IndexSnapshot,
    ResultItem,
};

pub use self::frecency::{
    FrecencyStore, PredictionContext, case_insensitive_suffix, time_bucket,
};
use self::frecency::now_epoch_s;

const BONUS_EXACT: i32 = 1_200;
const BONUS_ACRONYM_EXACT: i32 = 900;
const BONUS_PREFIX: i32 = 600;
const BONUS_ACRONYM_PREFIX: i32 = 450;
const BONUS_WORD_PREFIX: i32 = 250;
const PENALTY_BROKEN_UNRESOLVED: i32 = -500;

/// Reusable fuzzy matcher engine with zero per-candidate heap allocations.
pub struct FuzzyMatcher {
    matcher: Matcher,
    needle_buf: Vec<char>,
    haystack_buf: Vec<char>,
    query_lower: String,
    scored: Vec<(i32, usize)>,
}

impl Default for FuzzyMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FuzzyMatcher {
    /// Creates a reusable matcher with pre-allocated scratch buffers.
    pub fn new() -> Self {
        let mut config = Config::DEFAULT;
        config.prefer_prefix = true;
        Self {
            matcher: Matcher::new(config),
            needle_buf: Vec::with_capacity(64),
            haystack_buf: Vec::with_capacity(256),
            query_lower: String::with_capacity(64),
            scored: Vec::with_capacity(2_048),
        }
    }

    /// Matches indexed apps against `query`, writing up to `max_results` ranked items into `out`.
    ///
    /// Returns the total number of matching candidates before truncation.
    pub fn match_apps(
        &mut self,
        query: &str,
        index: &IndexSnapshot,
        frecency: &FrecencyStore,
        max_results: usize,
        out: &mut Vec<ResultItem>,
    ) -> usize {
        self.match_apps_filtered(query, Category::All, index, frecency, max_results, out)
    }

    /// Matches indexed apps respecting an active category filter pill.
    ///
    /// Returns `0` immediately when `category` excludes applications.
    pub fn match_apps_filtered(
        &mut self,
        query: &str,
        category: Category,
        index: &IndexSnapshot,
        frecency: &FrecencyStore,
        max_results: usize,
        out: &mut Vec<ResultItem>,
    ) -> usize {
        self.match_apps_with_context(
            query,
            category,
            index,
            frecency,
            &PredictionContext::default(),
            max_results,
            out,
        )
    }

    /// Matches indexed apps with prefix-memory and active-app/time/sequence context prediction.
    #[allow(clippy::too_many_arguments)]
    pub fn match_apps_with_context(
        &mut self,
        query: &str,
        category: Category,
        index: &IndexSnapshot,
        frecency: &FrecencyStore,
        pred_ctx: &PredictionContext<'_>,
        max_results: usize,
        out: &mut Vec<ResultItem>,
    ) -> usize {
        out.clear();
        if category != Category::All && category != Category::Apps {
            return 0;
        }

        let trimmed = query.trim();
        self.query_lower.clear();
        for ch in trimmed.chars() {
            for lc in ch.to_lowercase() {
                self.query_lower.push(lc);
            }
        }

        self.scored.clear();
        let now_s = now_epoch_s();
        let has_frecency = !frecency.is_empty();
        let q = self.query_lower.as_str();
        let ctx_scorer = frecency.context_scorer(q, pred_ctx, now_s);

        if q.is_empty() {
            for (idx, entry) in index.entries.iter().enumerate() {
                let f_boost = if has_frecency {
                    (frecency.boost_at(&entry.id, now_s) + ctx_scorer.extra_boost(&entry.id)) as i32
                } else {
                    0
                };
                let k_bonus = kind_bonus(entry);
                self.scored.push((f_boost + k_bonus, idx));
            }
        } else {
            let needle = Utf32Str::new(q, &mut self.needle_buf);
            let q_len = q.len();
            for (idx, entry) in index.entries.iter().enumerate() {
                let sk = entry.search_key.as_str();
                let mut bonus = 0i32;
                let mut acronym_hit = false;

                if sk == q {
                    bonus += BONUS_EXACT;
                } else if sk.starts_with(q) {
                    bonus += BONUS_PREFIX;
                } else if has_word_prefix(sk, q) {
                    bonus += BONUS_WORD_PREFIX;
                }

                if !entry.acronym.is_empty() && q_len <= entry.acronym.len() {
                    if entry.acronym == q {
                        bonus += BONUS_ACRONYM_EXACT;
                        acronym_hit = true;
                    } else if entry.acronym.starts_with(q) {
                        bonus += BONUS_ACRONYM_PREFIX;
                        acronym_hit = true;
                    }
                }

                let haystack = Utf32Str::new(sk, &mut self.haystack_buf);
                let fuzzy_score = self.matcher.fuzzy_match(haystack, needle);

                let base_score = match (fuzzy_score, acronym_hit) {
                    (Some(s), _) => s as i32,
                    (None, true) => 0,
                    (None, false) => continue,
                };

                let f_boost = if has_frecency {
                    (frecency.boost_at(&entry.id, now_s) + ctx_scorer.extra_boost(&entry.id)) as i32
                } else {
                    0
                };
                let k_bonus = kind_bonus(entry);
                self.scored
                    .push((base_score + bonus + f_boost + k_bonus, idx));
            }
        }

        let total_matches = self.scored.len();
        if total_matches == 0 || max_results == 0 {
            return total_matches;
        }

        let entries = &index.entries;
        let cmp = |a: &(i32, usize), b: &(i32, usize)| -> Ordering {
            b.0.cmp(&a.0)
                .then_with(|| entries[a.1].search_key.len().cmp(&entries[b.1].search_key.len()))
                .then_with(|| entries[a.1].search_key.cmp(&entries[b.1].search_key))
        };

        let take = total_matches.min(max_results);
        if total_matches > take {
            self.scored.select_nth_unstable_by(take - 1, cmp);
            self.scored[..take].sort_unstable_by(cmp);
        } else {
            self.scored.sort_unstable_by(cmp);
        }

        out.reserve(take);
        for &(score, idx) in &self.scored[..take] {
            out.push(to_result_item(&entries[idx], score));
        }

        total_matches
    }
}

#[inline]
fn kind_bonus(entry: &AppEntry) -> i32 {
    match entry.kind {
        AppKind::Win32 => 10,
        AppKind::Uwp => 8,
        AppKind::AppPath => 6,
        AppKind::Executable => 0,
        AppKind::BrokenShortcut => {
            if entry.target.is_empty() {
                PENALTY_BROKEN_UNRESOLVED
            } else {
                0
            }
        }
    }
}

#[inline]
fn has_word_prefix(search_key: &str, needle: &str) -> bool {
    let bytes = search_key.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if (*b == b' ' || *b == b'-' || *b == b'_') && i + 1 < bytes.len() {
            if let Some(tail) = search_key.get(i + 1..) {
                if tail.starts_with(needle) {
                    return true;
                }
            }
        }
    }
    false
}

fn to_result_item(entry: &AppEntry, score: i32) -> ResultItem {
    let is_unresolved_broken =
        entry.kind == AppKind::BrokenShortcut && entry.target.is_empty();

    let icon = if is_unresolved_broken {
        IconRef::Builtin(BuiltinIcon::Warning)
    } else if let Some(path) = &entry.icon_path {
        IconRef::ShellPath(path.clone())
    } else {
        IconRef::Builtin(BuiltinIcon::App)
    };

    let badge = match entry.kind {
        AppKind::Uwp => Some("Store".to_string()),
        AppKind::BrokenShortcut if entry.target.is_empty() => Some("Broken".to_string()),
        AppKind::AppPath if entry.subtitle == "Recovered from App Paths" => {
            Some("Recovered".to_string())
        }
        _ => None,
    };

    let kind_label = match entry.kind {
        AppKind::Win32 => "Desktop App",
        AppKind::Uwp => "UWP / Store App",
        AppKind::AppPath => "App Paths",
        AppKind::Executable => "Executable",
        AppKind::BrokenShortcut => "Broken Shortcut",
    };

    let mut preview_meta = Vec::with_capacity(3);
    preview_meta.push(("Type", kind_label.to_string()));
    if let Some(aumid) = &entry.aumid {
        preview_meta.push(("AUMID", aumid.clone()));
    } else if !entry.target.is_empty() {
        preview_meta.push(("Target", entry.target.clone()));
    }
    if let Some(wd) = &entry.working_dir {
        preview_meta.push(("Folder", wd.clone()));
    }

    let mut actions = Vec::with_capacity(4);
    actions.push(ActionItem {
        label: "Open",
        shortcut: "Enter",
        kind: ActionKind::Primary,
        badge: None,
        icon: BuiltinIcon::App,
    });
    if entry.aumid.is_none() && !entry.target.is_empty() {
        actions.push(ActionItem {
            label: "Run as Administrator",
            shortcut: "Ctrl+Shift+Enter",
            kind: ActionKind::RunElevated,
            badge: None,
            icon: BuiltinIcon::Shield,
        });
        actions.push(ActionItem {
            label: "Reveal in Explorer",
            shortcut: "Ctrl+Enter",
            kind: ActionKind::Reveal,
            badge: None,
            icon: BuiltinIcon::Folder,
        });
        actions.push(ActionItem {
            label: "Copy Path",
            shortcut: "Ctrl+C",
            kind: ActionKind::CopyPath,
            badge: None,
            icon: BuiltinIcon::Clipboard,
        });
    } else if entry.aumid.is_some() {
        actions.push(ActionItem {
            label: "Copy AUMID",
            shortcut: "Ctrl+C",
            kind: ActionKind::CopyPath,
            badge: None,
            icon: BuiltinIcon::Clipboard,
        });
    }

    let remove_label = if entry.kind == AppKind::BrokenShortcut {
        "Hold to Delete Shortcut"
    } else {
        "Uninstall App"
    };
    actions.push(ActionItem {
        label: remove_label,
        shortcut: "",
        kind: ActionKind::Remove,
        badge: Some("Hold ↵".to_string()),
        icon: BuiltinIcon::Trash,
    });

    ResultItem {
        id: entry.id.clone(),
        plugin_id: "apps",
        category: Category::Apps,
        title: entry.name.clone(),
        subtitle: entry.subtitle.clone(),
        score,
        icon,
        shortcut_hint: None,
        badge,
        inline_control: None,
        preview_meta,
        actions,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::indexer::build_synthetic_index;

    #[test]
    fn exact_prefix_and_acronym_ranking() {
        let index = build_synthetic_index(200);
        let frecency = FrecencyStore::in_memory();
        let mut matcher = FuzzyMatcher::new();
        let mut out = Vec::new();

        let total = matcher.match_apps("wt", &index, &frecency, 10, &mut out);
        assert!(total > 0);
        assert_eq!(out[0].title, "Windows Terminal");

        let total_exact = matcher.match_apps("notepad", &index, &frecency, 10, &mut out);
        assert!(total_exact > 0);
        assert_eq!(out[0].title, "Notepad");

        let none = matcher.match_apps("zzzz_no_such_app_999", &index, &frecency, 10, &mut out);
        assert_eq!(none, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn frecency_promotes_recently_used_app() {
        let index = build_synthetic_index(100);
        let mut frecency = FrecencyStore::in_memory();
        let mut matcher = FuzzyMatcher::new();
        let mut out = Vec::new();

        // Find Spotify entry ID and boost it heavily.
        let spotify_id = index
            .entries
            .iter()
            .find(|e| e.name == "Spotify")
            .unwrap()
            .id
            .clone();
        for _ in 0..5 {
            frecency.record_launch(&spotify_id);
        }

        let _ = matcher.match_apps("", &index, &frecency, 5, &mut out);
        assert_eq!(out[0].title, "Spotify");
    }

    #[test]
    fn category_filtering_excludes_non_apps() {
        let index = build_synthetic_index(50);
        let frecency = FrecencyStore::in_memory();
        let mut matcher = FuzzyMatcher::new();
        let mut out = Vec::new();

        assert_eq!(
            matcher.match_apps_filtered("win", Category::Calc, &index, &frecency, 10, &mut out),
            0
        );
        assert!(out.is_empty());
    }

    #[test]
    fn bench_2000_items_under_budget() {
        let index = build_synthetic_index(2_000);
        let frecency = FrecencyStore::in_memory();
        let mut matcher = FuzzyMatcher::new();
        let mut out = Vec::with_capacity(20);

        let queries = ["wt", "brave", "code", "term", "dell", "edge", "note", "calc"];
        // Warmup pass.
        for q in queries {
            let _ = matcher.match_apps(q, &index, &frecency, 12, &mut out);
        }

        let iterations = 40usize;
        let start = Instant::now();
        for i in 0..iterations {
            let q = queries[i % queries.len()];
            let _ = matcher.match_apps(q, &index, &frecency, 12, &mut out);
        }
        let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / iterations as f64;

        #[cfg(not(debug_assertions))]
        assert!(
            avg_ms < 2.0,
            "Release fuzzy match over 2,000 items averaged {avg_ms:.3} ms (budget < 2.0 ms)"
        );

        #[cfg(debug_assertions)]
        assert!(
            avg_ms < 25.0,
            "Debug fuzzy match over 2,000 items averaged {avg_ms:.3} ms (debug budget < 25.0 ms)"
        );
    }
}
