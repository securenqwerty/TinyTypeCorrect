//! Adaptive user memory with exponential decay (logical steps + wall time).
//!
//! Learns:
//! - Words the user reverted to (anti-fighting protection, both immediate for
//!   the current session and persistent across restarts after `learn_threshold`).
//! - Specific `original -> candidate` rejections so a word can be protected from
//!   one bad replacement without suppressing all future corrections.
//! - Personal word unigram and bigram frequencies for contextual disambiguation.
//!
//! Memory never fossilizes:
//! - Entries decay exponentially by both logical words typed and wall-clock days.
//! - Manually erasing an uncorrected word and typing a different one weakens
//!   protection on the original spelling (reverse adaptation).
//! - Accepting a correction weakens prior rejection score on the original word.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::MemoryConfig;

const PRUNE_INTERVAL: u64 = 250;
const MIN_EFFECTIVE_SCORE: f64 = 0.05;
const PAIR_SEP: char = '\t';

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub score: f64,
    pub last_step: u64,
    pub last_ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RejectionEntry {
    pub score: f64,
    pub last_step: u64,
    pub last_ts: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UserMemory {
    pub step: u64,
    pub words: HashMap<String, Entry>,
    pub bigrams: HashMap<String, HashMap<String, Entry>>,
    pub rejections: HashMap<String, RejectionEntry>,
    /// Keyed by `"original\tcandidate"` for valid JSON serialization.
    pub pair_rejections: HashMap<String, RejectionEntry>,

    /// Immediate anti-nag protection for the current daemon session.
    #[serde(skip)]
    session_suppressed: HashSet<String>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    config: MemoryConfig,
}

#[derive(Debug, Clone)]
pub struct MemoryStats {
    pub step: u64,
    pub words: usize,
    pub bigrams: usize,
    pub rejections: usize,
    pub pair_rejections: usize,
    pub protected_words: usize,
}

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn decay_factor(
    last_step: u64,
    last_ts: u64,
    now_step: u64,
    now_ts: u64,
    cfg: &MemoryConfig,
) -> f64 {
    let delta_steps = now_step.saturating_sub(last_step) as f64;
    let delta_days = now_ts.saturating_sub(last_ts) as f64 / 86_400.0;
    let mut exponent = 0.0;
    if cfg.half_life_steps > 0.0 {
        exponent += delta_steps / cfg.half_life_steps;
    }
    if cfg.half_life_days > 0.0 {
        exponent += delta_days / cfg.half_life_days;
    }
    if exponent <= 0.0 {
        1.0
    } else {
        0.5_f64.powf(exponent)
    }
}

fn effective_entry(entry: &Entry, now_step: u64, now_ts: u64, cfg: &MemoryConfig) -> f64 {
    entry.score * decay_factor(entry.last_step, entry.last_ts, now_step, now_ts, cfg)
}

fn effective_rejection(
    entry: &RejectionEntry,
    now_step: u64,
    now_ts: u64,
    cfg: &MemoryConfig,
) -> f64 {
    entry.score * decay_factor(entry.last_step, entry.last_ts, now_step, now_ts, cfg)
}

fn pair_key(original: &str, candidate: &str) -> String {
    let mut key = String::with_capacity(original.len() + 1 + candidate.len());
    key.push_str(original);
    key.push(PAIR_SEP);
    key.push_str(candidate);
    key
}

impl UserMemory {
    pub fn empty(config: MemoryConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn load(path: &Path, config: MemoryConfig) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::empty(config);
        };
        let mut memory: UserMemory = match serde_json::from_str(&text) {
            Ok(parsed) => parsed,
            Err(err) => {
                crate::log_warn!(
                    "memory: ignoring unreadable {}: {err}",
                    path.display()
                );
                return Self::empty(config);
            }
        };
        memory.config = config;
        memory.dirty = false;
        memory
    }

    pub fn set_config(&mut self, config: MemoryConfig) {
        self.config = config;
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn save_atomic(&mut self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec(self).context("cannot serialize user memory")?;
        fs::write(&tmp, data).with_context(|| format!("cannot write {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| format!("cannot rename to {}", path.display()))?;
        self.dirty = false;
        Ok(())
    }

    pub fn stats(&self) -> MemoryStats {
        let ts = now_ts();
        let bigram_count: usize = self.bigrams.values().map(HashMap::len).sum();
        let protected_words = self
            .rejections
            .iter()
            .filter(|(w, e)| {
                self.session_suppressed.contains(w.as_str())
                    || effective_rejection(e, self.step, ts, &self.config)
                        >= self.config.learn_threshold
            })
            .count();
        MemoryStats {
            step: self.step,
            words: self.words.len(),
            bigrams: bigram_count,
            rejections: self.rejections.len(),
            pair_rejections: self.pair_rejections.len(),
            protected_words,
        }
    }

    pub fn record_commit(&mut self, prev: Option<&str>, word: &str) {
        if !self.config.enabled {
            return;
        }
        let word = word.to_lowercase();
        if word.is_empty() {
            return;
        }
        let ts = now_ts();
        self.record_commit_at(prev, &word, ts);
    }

    fn record_commit_at(&mut self, prev: Option<&str>, word: &str, ts: u64) {
        self.step = self.step.saturating_add(1);
        self.bump_word(word, 1.0, ts);
        if let Some(prev) = prev {
            let prev = prev.to_lowercase();
            if !prev.is_empty() {
                self.bump_bigram(&prev, word, 1.0, ts);
            }
        }
        self.dirty = true;
        if self.step % PRUNE_INTERVAL == 0 {
            self.prune(ts);
        }
    }

    pub fn record_rejection(&mut self, original: &str, corrected: &str) {
        if !self.config.enabled {
            return;
        }
        let orig = original.to_lowercase();
        let corr = corrected.to_lowercase();
        if orig.is_empty() {
            return;
        }
        let ts = now_ts();
        self.record_rejection_at(&orig, &corr, ts);
    }

    fn record_rejection_at(&mut self, orig: &str, corr: &str, ts: u64) {
        self.session_suppressed.insert(orig.to_owned());
        self.bump_rejection(orig, 1.0, ts);
        if !corr.is_empty() && corr != orig {
            let key = pair_key(orig, corr);
            self.bump_pair_rejection(&key, 1.5, ts);
        }
        self.bump_word(orig, 1.0, ts);
        self.dirty = true;
    }

    /// Reverse adaptation when the user manually erases an uncorrected word
    /// and replaces it with `manual_fix`.
    pub fn record_self_correction(&mut self, typed: &str, manual_fix: &str, prev: Option<&str>) {
        if !self.config.enabled {
            return;
        }
        let typed = typed.to_lowercase();
        let fix = manual_fix.to_lowercase();
        if typed.is_empty() || fix.is_empty() || typed == fix {
            return;
        }
        let ts = now_ts();
        self.record_self_correction_at(&typed, &fix, prev, ts);
    }

    fn record_self_correction_at(
        &mut self,
        typed: &str,
        fix: &str,
        prev: Option<&str>,
        ts: u64,
    ) {
        self.session_suppressed.remove(typed);
        if let Some(entry) = self.rejections.get_mut(typed) {
            let eff = effective_rejection(entry, self.step, ts, &self.config) - 1.2;
            if eff <= 0.0 {
                self.rejections.remove(typed);
            } else {
                entry.score = eff;
                entry.last_step = self.step;
                entry.last_ts = ts;
            }
        }
        let key = pair_key(typed, fix);
        self.pair_rejections.remove(&key);
        self.bump_word(fix, 1.0, ts);
        if let Some(prev) = prev {
            let prev = prev.to_lowercase();
            if !prev.is_empty() {
                self.bump_bigram(&prev, fix, 1.0, ts);
            }
        }
        self.dirty = true;
    }

    /// Slightly weakens prior rejection score on `original` when the user
    /// accepts an autocorrection instead of undoing it.
    pub fn record_accepted_correction(&mut self, original: &str, corrected: &str) {
        if !self.config.enabled {
            return;
        }
        let orig = original.to_lowercase();
        let corr = corrected.to_lowercase();
        let ts = now_ts();
        if let Some(entry) = self.rejections.get_mut(&orig) {
            let eff = effective_rejection(entry, self.step, ts, &self.config) * 0.6;
            if eff < MIN_EFFECTIVE_SCORE {
                self.rejections.remove(&orig);
            } else {
                entry.score = eff;
                entry.last_step = self.step;
                entry.last_ts = ts;
            }
            self.dirty = true;
        }
        let key = pair_key(&orig, &corr);
        if let Some(entry) = self.pair_rejections.get_mut(&key) {
            let eff = effective_rejection(entry, self.step, ts, &self.config) * 0.6;
            if eff < MIN_EFFECTIVE_SCORE {
                self.pair_rejections.remove(&key);
            } else {
                entry.score = eff;
                entry.last_step = self.step;
                entry.last_ts = ts;
            }
            self.dirty = true;
        }
    }

    pub fn is_protected(&self, word: &str) -> bool {
        if !self.config.enabled {
            return false;
        }
        let lower = word.to_lowercase();
        if self.session_suppressed.contains(&lower) {
            return true;
        }
        self.is_protected_at(&lower, now_ts())
    }

    fn is_protected_at(&self, lower: &str, ts: u64) -> bool {
        let Some(entry) = self.rejections.get(lower) else {
            return false;
        };
        effective_rejection(entry, self.step, ts, &self.config) >= self.config.learn_threshold
    }

    pub fn is_pair_suppressed(&self, original: &str, candidate: &str) -> bool {
        if !self.config.enabled {
            return false;
        }
        let key = pair_key(&original.to_lowercase(), &candidate.to_lowercase());
        let Some(entry) = self.pair_rejections.get(&key) else {
            return false;
        };
        effective_rejection(entry, self.step, now_ts(), &self.config) >= 1.0
    }

    pub fn unigram_boost(&self, word: &str) -> f64 {
        if !self.config.enabled {
            return 0.0;
        }
        let Some(entry) = self.words.get(&word.to_lowercase()) else {
            return 0.0;
        };
        let eff = effective_entry(entry, self.step, now_ts(), &self.config);
        (0.35 * (1.0 + eff).ln()).min(1.2)
    }

    pub fn bigram_boost(&self, prev: &str, word: &str) -> f64 {
        if !self.config.enabled {
            return 0.0;
        }
        let prev = prev.to_lowercase();
        let word = word.to_lowercase();
        let Some(entry) = self.bigrams.get(&prev).and_then(|m| m.get(&word)) else {
            return 0.0;
        };
        let eff = effective_entry(entry, self.step, now_ts(), &self.config);
        (0.9 * (1.0 + eff).ln()).min(2.4)
    }

    pub fn forget(&mut self, word: &str) -> bool {
        let lower = word.to_lowercase();
        let mut removed = false;
        removed |= self.session_suppressed.remove(&lower);
        removed |= self.words.remove(&lower).is_some();
        removed |= self.rejections.remove(&lower).is_some();
        removed |= self.bigrams.remove(&lower).is_some();
        for nexts in self.bigrams.values_mut() {
            removed |= nexts.remove(&lower).is_some();
        }
        self.bigrams.retain(|_, v| !v.is_empty());
        let prefix = format!("{lower}{PAIR_SEP}");
        let suffix = format!("{PAIR_SEP}{lower}");
        let before = self.pair_rejections.len();
        self.pair_rejections
            .retain(|k, _| !k.starts_with(&prefix) && !k.ends_with(&suffix));
        removed |= self.pair_rejections.len() != before;
        if removed {
            self.dirty = true;
        }
        removed
    }

    pub fn reset(&mut self) {
        self.step = 0;
        self.words.clear();
        self.bigrams.clear();
        self.rejections.clear();
        self.pair_rejections.clear();
        self.session_suppressed.clear();
        self.dirty = true;
    }

    fn bump_word(&mut self, word: &str, delta: f64, ts: u64) {
        let step = self.step;
        let cfg = &self.config;
        if let Some(entry) = self.words.get_mut(word) {
            entry.score = effective_entry(entry, step, ts, cfg) + delta;
            entry.last_step = step;
            entry.last_ts = ts;
        } else {
            self.words.insert(
                word.to_owned(),
                Entry {
                    score: delta,
                    last_step: step,
                    last_ts: ts,
                },
            );
        }
    }

    fn bump_bigram(&mut self, prev: &str, word: &str, delta: f64, ts: u64) {
        let step = self.step;
        let cfg = &self.config;
        let map = self.bigrams.entry(prev.to_owned()).or_default();
        if let Some(entry) = map.get_mut(word) {
            entry.score = effective_entry(entry, step, ts, cfg) + delta;
            entry.last_step = step;
            entry.last_ts = ts;
        } else {
            map.insert(
                word.to_owned(),
                Entry {
                    score: delta,
                    last_step: step,
                    last_ts: ts,
                },
            );
        }
    }

    fn bump_rejection(&mut self, word: &str, delta: f64, ts: u64) {
        let step = self.step;
        let cfg = &self.config;
        if let Some(entry) = self.rejections.get_mut(word) {
            entry.score = effective_rejection(entry, step, ts, cfg) + delta;
            entry.last_step = step;
            entry.last_ts = ts;
        } else {
            self.rejections.insert(
                word.to_owned(),
                RejectionEntry {
                    score: delta,
                    last_step: step,
                    last_ts: ts,
                },
            );
        }
    }

    fn bump_pair_rejection(&mut self, key: &str, delta: f64, ts: u64) {
        let step = self.step;
        let cfg = &self.config;
        if let Some(entry) = self.pair_rejections.get_mut(key) {
            entry.score = effective_rejection(entry, step, ts, cfg) + delta;
            entry.last_step = step;
            entry.last_ts = ts;
        } else {
            self.pair_rejections.insert(
                key.to_owned(),
                RejectionEntry {
                    score: delta,
                    last_step: step,
                    last_ts: ts,
                },
            );
        }
    }

    fn prune(&mut self, ts: u64) {
        let step = self.step;
        let cfg = &self.config;
        self.words
            .retain(|_, e| effective_entry(e, step, ts, cfg) >= MIN_EFFECTIVE_SCORE);
        self.rejections
            .retain(|_, e| effective_rejection(e, step, ts, cfg) >= MIN_EFFECTIVE_SCORE);
        self.pair_rejections
            .retain(|_, e| effective_rejection(e, step, ts, cfg) >= MIN_EFFECTIVE_SCORE);
        for nexts in self.bigrams.values_mut() {
            nexts.retain(|_, e| effective_entry(e, step, ts, cfg) >= MIN_EFFECTIVE_SCORE);
        }
        self.bigrams.retain(|_, nexts| !nexts.is_empty());

        if self.words.len() > cfg.max_words {
            let mut ranked: Vec<(String, f64)> = self
                .words
                .iter()
                .map(|(k, e)| (k.clone(), effective_entry(e, step, ts, cfg)))
                .collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
            ranked.truncate(cfg.max_words);
            let keep: HashSet<String> = ranked.into_iter().map(|(k, _)| k).collect();
            self.words.retain(|k, _| keep.contains(k));
        }

        let bigram_count: usize = self.bigrams.values().map(HashMap::len).sum();
        if bigram_count > cfg.max_bigrams {
            let mut ranked: Vec<(String, String, f64)> = Vec::with_capacity(bigram_count);
            for (prev, nexts) in &self.bigrams {
                for (word, entry) in nexts {
                    ranked.push((
                        prev.clone(),
                        word.clone(),
                        effective_entry(entry, step, ts, cfg),
                    ));
                }
            }
            ranked.sort_by(|a, b| b.2.total_cmp(&a.2));
            ranked.truncate(cfg.max_bigrams);
            let mut rebuilt: HashMap<String, HashMap<String, Entry>> = HashMap::new();
            for (prev, word, _) in ranked {
                if let Some(entry) = self.bigrams.get(&prev).and_then(|m| m.get(&word)).cloned() {
                    rebuilt.entry(prev).or_default().insert(word, entry);
                }
            }
            self.bigrams = rebuilt;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> MemoryConfig {
        MemoryConfig {
            enabled: true,
            learn_threshold: 2.0,
            half_life_steps: 100.0,
            half_life_days: 30.0,
            max_words: 100,
            max_bigrams: 100,
        }
    }

    #[test]
    fn immediate_session_suppression_and_persistent_learning() {
        let mut mem = UserMemory::empty(test_cfg());
        let ts = now_ts();
        assert!(!mem.is_protected("кекв"));
        // One rejection immediately suppresses in this session, but not persistently.
        mem.record_rejection_at("кекв", "кекс", ts);
        assert!(mem.is_protected("кекв"));
        assert!(!mem.is_protected_at("кекв", ts));
        assert!(mem.is_pair_suppressed("кекв", "кекс"));
        // Second rejection crosses learn_threshold and persists across restarts.
        mem.record_rejection_at("кекв", "кекс", ts);
        assert!(mem.is_protected_at("кекв", ts));
    }

    #[test]
    fn decay_unlearns_old_rejections() {
        let mut mem = UserMemory::empty(test_cfg());
        let ts = now_ts();
        mem.record_rejection_at("опечтка", "опечатка", ts);
        mem.record_rejection_at("опечтка", "опечатка", ts);
        assert!(mem.is_protected_at("опечтка", ts));
        // Advance far beyond half_life_steps.
        mem.step += 500;
        assert!(!mem.is_protected_at("опечтка", ts));
    }

    #[test]
    fn self_correction_reverses_protection_and_boosts_fix() {
        let mut mem = UserMemory::empty(test_cfg());
        let ts = now_ts();
        mem.record_rejection_at("привт", "привет", ts);
        mem.record_rejection_at("привт", "привет", ts);
        assert!(mem.is_protected("привт"));

        mem.record_self_correction_at("привт", "привет", Some("очень"), ts);
        assert!(!mem.is_protected("привт"));
        assert!(!mem.is_protected_at("привт", ts));
        assert!(mem.bigram_boost("очень", "привет") > 0.0);
        assert!(mem.unigram_boost("привет") > 0.0);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "tinytc-mem-test-{}",
            std::process::id()
        ));
        let path = dir.join("memory.json");
        let _ = fs::remove_dir_all(&dir);

        let ts = now_ts();
        let mut mem = UserMemory::empty(test_cfg());
        mem.record_commit_at(Some("добрый"), "вечер", ts);
        mem.record_rejection_at("кусь", "куст", ts);
        mem.record_rejection_at("кусь", "куст", ts);
        mem.save_atomic(&path).unwrap();
        assert!(!mem.is_dirty());

        let loaded = UserMemory::load(&path, test_cfg());
        assert_eq!(loaded.step, 1);
        assert!(loaded.is_protected("кусь"));
        assert!(loaded.is_pair_suppressed("кусь", "куст"));
        assert!(loaded.bigram_boost("добрый", "вечер") > 0.0);

        let _ = fs::remove_dir_all(&dir);
    }
}
