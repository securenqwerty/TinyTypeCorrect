//! Compact offline lexicon searched with the same UTF-8 Levenshtein
//! automata used by Tantivy's fuzzy term query.
mod decoder;
mod spatial;
pub use spatial::en_to_ru;
use super::{Decision, Model, Request};
use crate::config::user_words_path;
use crate::config::DictionaryConfig;
use crate::memory::UserMemory;
use fst::{IntoStreamer, Map, Streamer};
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::{Arc, OnceLock, RwLock};

const MAX_WORD_CHARS: usize = 40;
const BUNDLED_EN: &str = include_str!("../../data/en_50k.txt");
const BUNDLED_RU: &str = include_str!("../../data/ru_50k.txt");

type Words = BTreeMap<String, u64>;

fn matcher(max: usize) -> &'static LevenshteinAutomatonBuilder {
    static BUILDERS: [OnceLock<LevenshteinAutomatonBuilder>; 2] =
        [OnceLock::new(), OnceLock::new()];
    BUILDERS[max - 1].get_or_init(|| LevenshteinAutomatonBuilder::new(max as u8, true))
}

pub struct Dictionary {
    name: String,
    index: Map<Vec<u8>>,
    options: DictionaryConfig,
    russian: Option<&'static spellbook::Dictionary>,
    pairs: HashMap<String, HashSet<String>>,
    joined: HashMap<String, String>,
    phrase_index: Option<fst::Set<Vec<u8>>>,
    memory: Option<Arc<RwLock<UserMemory>>>,
}

fn russian_dictionary() -> &'static spellbook::Dictionary {
    static RU: OnceLock<spellbook::Dictionary> = OnceLock::new();
    RU.get_or_init(|| {
        spellbook::Dictionary::new(
            include_str!("../../data/ru_RU.aff"),
            include_str!("../../data/ru_RU.dic"),
        )
        .expect("bundled Russian dictionary")
    })
}

fn russian(word: &str) -> bool {
    word.chars().all(|c| matches!(c, 'а'..='я' | 'ё'))
}

fn position(c: char) -> Option<(i32, i32)> {
    spatial::position(c)
}

fn adjacent(a: char, b: char) -> bool {
    spatial::adjacent(a, b)
}

impl Dictionary {
    #[cfg(test)]
    pub fn new(name: &str, config: &DictionaryConfig) -> Dictionary {
        Self::new_with_memory(name, config, None)
    }

    pub fn new_with_memory(
        name: &str,
        config: &DictionaryConfig,
        memory: Option<Arc<RwLock<UserMemory>>>,
    ) -> Dictionary {
        let mut entries = Words::new();
        if config.bundled {
            if config.morphology {
                // Include rare dictionary stems for multi-edit searches.
                // Affixed forms are still checked by Spellbook.
                for line in include_str!("../../data/ru_RU.dic").lines() {
                    let stem = line.split('/').next().unwrap_or_default();
                    if stem.chars().count() >= 6 && russian(stem) {
                        add_word(&mut entries, stem, 1);
                    }
                }
            }
            if !config.russian_only {
                add_text(&mut entries, BUNDLED_EN);
            }
            // Subtitles contain a few common typos. User word lists still win.
            for line in BUNDLED_RU.lines() {
                if !matches!(
                    line.split_whitespace().next(),
                    Some("потомучто" | "вобщем" | "пожалуста" | "незнаю")
                ) {
                    add_line(&mut entries, line);
                }
            }
            add_text(&mut entries, include_str!("../../data/ru_extra.txt"));
        }
        for path in &config.words {
            let path = crate::config::expand_tilde(path);
            match File::open(&path) {
                Ok(file) => add_reader(&mut entries, BufReader::new(file)),
                Err(_) => crate::log_debug!("dictionary: cannot read {}", path.display()),
            }
        }
        // Words added through the CLI are always part of the lexicon.
        if let Ok(file) = File::open(user_words_path()) {
            add_reader(&mut entries, BufReader::new(file));
        }
        for word in &config.extra_words {
            add_word(&mut entries, word, 1);
        }
        let mut pairs: HashMap<String, HashSet<String>> = HashMap::new();
        let mut joined = HashMap::new();
        let built_in = if config.bundled {
            include_str!("../../data/ru_phrases.txt")
        } else {
            ""
        };
        for line in built_in
            .lines()
            .chain(config.phrases.iter().map(String::as_str))
        {
            let words: Vec<_> = line.split_whitespace().map(str::to_lowercase).collect();
            if words.len() < 2 || !words.iter().all(|w| w.chars().all(char::is_alphabetic)) {
                continue;
            }
            for word in &words {
                add_word(&mut entries, word, 1);
            }
            for pair in words.windows(2) {
                pairs
                    .entry(pair[0].clone())
                    .or_default()
                    .insert(pair[1].clone());
                joined.insert(pair.concat(), pair.join(" "));
            }
            if config.phrase_decoder {
                for triple in words.windows(3) {
                    pairs
                        .entry(triple[..2].join(" "))
                        .or_default()
                        .insert(triple[2].clone());
                }
            }
            joined.insert(words.concat(), words.join(" "));
        }
        // Warm up the shared builders outside the input loop.
        for max in 1..=config.max_distance.min(2) {
            matcher(max);
        }
        Dictionary {
            name: name.to_string(),
            index: Map::from_iter(entries).expect("sorted unique words"),
            options: config.clone(),
            russian: (config.bundled && config.morphology).then(russian_dictionary),
            pairs,
            phrase_index: config.phrase_decoder.then(|| decoder::index(joined.keys())),
            joined,
            memory,
        }
    }

    fn is_known_word(&self, word: &str, lower: &str) -> bool {
        let ru = russian(lower);
        self.frequency(lower).is_some()
            || (ru
                && self
                    .russian
                    .is_some_and(|d| d.check(word) || d.check(lower)))
            || (!ru && self.english_inflection_valid(lower))
    }

    fn english_inflection_valid(&self, lower: &str) -> bool {
        if !lower.is_ascii() || lower.len() < 4 {
            return false;
        }
        let known_stem = |stem: &str| {
            stem.len() >= 2 && self.frequency(stem).unwrap_or(0) >= 50
        };
        if let Some(stem) = lower.strip_suffix("ies") {
            let mut y = String::with_capacity(stem.len() + 1);
            y.push_str(stem);
            y.push('y');
            if known_stem(&y) {
                return true;
            }
        }
        if let Some(stem) = lower.strip_suffix("ied") {
            let mut y = String::with_capacity(stem.len() + 1);
            y.push_str(stem);
            y.push('y');
            if known_stem(&y) {
                return true;
            }
        }
        for suffix in ["ing", "est", "ed", "er", "es", "ly", "s", "d"] {
            let Some(stem) = lower.strip_suffix(suffix) else {
                continue;
            };
            if known_stem(stem) {
                return true;
            }
            // Dropped silent 'e': typing -> type, baked -> bake.
            if matches!(suffix, "ing" | "er" | "est" | "ed") {
                let mut with_e = String::with_capacity(stem.len() + 1);
                with_e.push_str(stem);
                with_e.push('e');
                if known_stem(&with_e) {
                    return true;
                }
            }
            // Doubled final consonant: running -> run, stopped -> stop.
            if matches!(suffix, "ing" | "ed" | "er" | "est") && stem.len() >= 3 {
                let bytes = stem.as_bytes();
                if bytes[bytes.len() - 1] == bytes[bytes.len() - 2]
                    && known_stem(&stem[..stem.len() - 1])
                {
                    return true;
                }
            }
        }
        false
    }

    fn frequency(&self, word: &str) -> Option<u32> {
        self.index.get(word).map(|f| f as u32)
    }

    fn followers(&self, context: &str) -> Option<&HashSet<String>> {
        let mut words = context.split_whitespace().rev();
        let last = words.next()?.to_lowercase();
        if self.options.phrase_decoder {
            if let Some(first) = words.next() {
                let prefix = format!("{} {last}", first.to_lowercase());
                if let Some(next) = self.pairs.get(&prefix) {
                    return Some(next);
                }
            }
        }
        self.pairs.get(&last)
    }

    fn split_decision(&self, word: &str, next: Option<&HashSet<String>>) -> Decision {
        if self.options.split_words {
            if let Some(phrase) = self.split(word, next) {
                return Decision::Replace(phrase);
            }
        }
        Decision::NoOpinion
    }

    fn split(&self, word: &str, next: Option<&HashSet<String>>) -> Option<String> {
        if let Some(phrase) = self.joined.get(word) {
            return Some(phrase.clone());
        }
        // Without phrase evidence, require two frequent, substantial words
        // and a unique boundary. Avoid splitting unknown names into particles.
        let len = word.chars().count();
        if len < 8 {
            return None;
        }
        let mut result = None;
        for (i, (boundary, _)) in word.char_indices().enumerate() {
            if i < 2 || len - i < 3 {
                continue;
            }
            let (left, right) = word.split_at(boundary);
            let contextual = next.is_some_and(|set| set.contains(left));
            if left == "не" && self.russian.is_some_and(|d| d.check(right)) {
                return Some(format!("{left} {right}"));
            }
            if i >= 3
                && self.frequency(left).unwrap_or(0) >= if contextual { 1 } else { 500 }
                && self.frequency(right).unwrap_or(0) >= 500
            {
                if result.is_some() {
                    return None;
                }
                result = Some(format!("{left} {right}"));
            }
        }
        result
    }

    // Try local edits against the affix dictionary. General Hunspell
    // suggestion generation also scans distant stems and stalls fast typing.
    fn inflection(
        &self,
        word: &str,
        prev: Option<&str>,
        next: Option<&HashSet<String>>,
    ) -> Option<String> {
        let dict = self.russian?;
        let mem = self.memory.as_ref().and_then(|m| m.read().ok());
        let mut target_buf = ['\0'; spatial::MAX_STACK_CHARS];
        let target_len = spatial::fill_chars(word, &mut target_buf);
        let mut cand_buf = ['\0'; spatial::MAX_STACK_CHARS];
        let mut best = None;
        let mut top = f64::NEG_INFINITY;
        let mut second = f64::NEG_INFINITY;
        let mut candidate = String::with_capacity(word.len() + 2);
        let mut consider = |s: &str| {
            if s == word || !dict.check(s) {
                return;
            }
            if mem.as_ref().is_some_and(|m| m.is_pair_suppressed(word, s)) {
                return;
            }
            let cand_len = spatial::fill_chars(s, &mut cand_buf);
            let edit = spatial::weighted_edit_cost(&target_buf[..target_len], &cand_buf[..cand_len]);
            let mut score = -2.0 * edit;
            if next.is_some_and(|set| set.contains(s)) {
                score += 2.4;
            }
            if let Some(m) = mem.as_ref() {
                if let Some(p) = prev {
                    score += m.bigram_boost(p, s);
                }
                score += m.unigram_boost(s);
            }
            if score > top {
                second = top;
                top = score;
                best = Some(s.to_owned());
            } else {
                second = second.max(score);
            }
        };
        for (i, original) in word.char_indices() {
            let (start, end) = word.split_at(i);
            let rest = &end[original.len_utf8()..];
            if i > 0 {
                candidate.clear();
                candidate.push_str(start);
                candidate.push_str(rest);
                consider(&candidate);
            }
            if let Some(c) = rest.chars().next() {
                if c != original {
                    candidate.clear();
                    candidate.push_str(start);
                    candidate.push(c);
                    candidate.push(original);
                    candidate.push_str(&rest[c.len_utf8()..]);
                    consider(&candidate);
                }
            }
            for c in ('а'..='я').chain(['ё']) {
                if self.options.missing_letters && !start.ends_with(c) {
                    candidate.clear();
                    candidate.push_str(start);
                    candidate.push(c);
                    candidate.push_str(end);
                    consider(&candidate);
                }
                if c != original && (i > 0 || adjacent(c, original)) {
                    candidate.clear();
                    candidate.push_str(start);
                    candidate.push(c);
                    candidate.push_str(rest);
                    consider(&candidate);
                }
            }
        }
        if self.options.missing_letters {
            for c in ('а'..='я').chain(['ё']) {
                if !word.ends_with(c) {
                    candidate.clear();
                    candidate.push_str(word);
                    candidate.push(c);
                    consider(&candidate);
                }
            }
        }
        if top - second < self.options.min_margin {
            return None;
        }
        best
    }

    fn best_candidate(
        &self,
        word: &str,
        prev: Option<&str>,
        next: Option<&HashSet<String>>,
        capitalized: bool,
    ) -> Option<String> {
        let mut target_buf = ['\0'; spatial::MAX_STACK_CHARS];
        let n = spatial::fill_chars(word, &mut target_buf);
        let target = &target_buf[..n];
        let mut cand_buf = ['\0'; spatial::MAX_STACK_CHARS];
        let ru = russian(word);
        let max = self
            .options
            .max_distance
            .min(if ru && n < 6 { 1 } else { 2 });
        if max == 0 {
            return None;
        }
        let mem = self.memory.as_ref().and_then(|m| m.read().ok());
        let mut best = None;
        let mut top = f64::NEG_INFINITY;
        let mut runner_up = f64::NEG_INFINITY;
        let mut nearest = usize::MAX;
        // Most typos are one edit away. Escalate only when the first
        // search lacks a strong winner. Never score a candidate twice.
        let margin = self.options.min_margin.max(0.0);
        let mut strong_spatial_match = false;
        for radius in 1..=max {
            let query = matcher(radius).build_dfa(word);
            let mut hits = self.index.search_with_state(&query).into_stream();
            while let Some((bytes, count, state)) = hits.next() {
                let Distance::Exact(distance) = query.distance(state) else {
                    continue;
                };
                let distance = distance as usize;
                if distance != radius {
                    continue;
                }
                let candidate = std::str::from_utf8(bytes).expect("UTF-8 dictionary");
                if ru != russian(candidate) {
                    continue;
                }
                if mem.as_ref().is_some_and(|m| m.is_pair_suppressed(word, candidate)) {
                    continue;
                }
                let freq = count as u32;
                let m = spatial::fill_chars(candidate, &mut cand_buf);
                let letters = &cand_buf[..m];
                if !self.options.missing_letters && m > n {
                    continue;
                }
                let contextual = next.is_some_and(|set| set.contains(candidate));
                let edit_cost = spatial::weighted_edit_cost(target, letters);
                let nearby = distance == 1
                    && m == n
                    && target
                        .iter()
                        .zip(letters)
                        .find(|(a, b)| a != b)
                        .is_some_and(|(&a, &b)| adjacent(a, b));
                if n == 3 && m < 3 && !contextual {
                    continue;
                }
                if n == 3 && !contextual && (edit_cost > 0.75 || freq < 1000) {
                    continue;
                }
                if ru && !contextual && capitalized && m == n && freq < 1000 {
                    continue;
                }
                if ru
                    && !contextual
                    && distance == 1
                    && m == n
                    && target[0] != letters[0]
                    && n > 3
                    && !nearby
                    && freq < 2000
                {
                    continue;
                }
                // Accept a rare two-edit match only with strong physical
                // evidence: one adjacent key and an omitted repeated consonant.
                let missed_double = distance == 2
                    && n >= 7
                    && m == n + 1
                    && (1..m).any(|j| {
                        letters[j] == letters[j - 1]
                            && target
                                .iter()
                                .zip(letters[..j].iter().chain(&letters[j + 1..]))
                                .all(|(&a, &b)| a == b || adjacent(a, b))
                    });
                let spatial_bonus = if self.options.phrase_decoder
                    && ru
                    && distance == 2
                    && m == n
                    && n >= 6
                    && (freq >= 500 || contextual)
                {
                    decoder::two_key_score(target, letters)
                } else {
                    None
                };
                if ru
                    && distance == 2
                    && spatial_bonus.is_none()
                    && !contextual
                    && !missed_double
                    && edit_cost > 1.55
                    && (freq < 100 || m <= n || target[0] != letters[0])
                {
                    continue;
                }
                let mut score = (freq.max(1) as f64).log10() - 2.35 * edit_cost;
                if let Some(sb) = spatial_bonus {
                    score += sb * 0.35;
                }
                if missed_double {
                    score += 0.6;
                }
                if contextual {
                    score += 2.4;
                }
                if let Some(m) = mem.as_ref() {
                    if let Some(p) = prev {
                        score += m.bigram_boost(p, candidate);
                    }
                    score += m.unigram_boost(candidate);
                }
                if ru && n >= 6 && n == m + 1 && target[..m] == letters[..m] {
                    // Avoid cutting a plausible inflection down to a common stem.
                    score -= 0.8;
                }
                nearest = nearest.min(distance);
                if score > top {
                    runner_up = top;
                    top = score;
                    best = Some(candidate.to_owned());
                    strong_spatial_match = missed_double || spatial_bonus.is_some();
                } else {
                    runner_up = runner_up.max(score);
                }
            }
            if top >= 0.4 && top - runner_up >= margin {
                break;
            }
        }
        let confident = best.is_some() && top - runner_up >= margin;
        if ru && n >= 5 && !capitalized && !strong_spatial_match && (!confident || nearest > 1) {
            if let Some(form) = self.inflection(word, prev, next) {
                return Some(form);
            }
        }
        if !confident {
            return None;
        }
        best
    }
}

impl Model for Dictionary {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide(&self, request: &Request<'_>) -> Decision {
        let lower = request.word.to_lowercase();
        let ru = russian(&lower);
        if self
            .memory
            .as_ref()
            .and_then(|m| m.read().ok())
            .is_some_and(|m| m.is_protected(&lower))
        {
            return Decision::Accept;
        }
        if (!ru && (self.options.russian_only || !lower.chars().all(|c| c.is_ascii_lowercase())))
            || self.is_known_word(request.word, &lower)
        {
            return Decision::Accept;
        }
        let len = lower.chars().count();
        if !(3..=MAX_WORD_CHARS).contains(&len) {
            return Decision::NoOpinion;
        }
        if request.word.chars().skip(1).any(char::is_uppercase)
            && request.word.chars().any(char::is_lowercase)
        {
            return Decision::Accept;
        }
        // Leave short ALL-CAPS acronyms untouched (e.g. API, SQL, URL, PDF, CLI).
        if len <= 3 && request.word.chars().all(char::is_uppercase) {
            return Decision::Accept;
        }
        let prev = request
            .context
            .split_whitespace()
            .next_back()
            .map(str::to_lowercase);
        let prev_ref = prev.as_deref();
        let next = if self.options.use_context {
            self.followers(request.context)
        } else {
            None
        };
        if ru && self.joined.contains_key(&lower) {
            return self.split_decision(&lower, next);
        }
        match self.best_candidate(
            &lower,
            prev_ref,
            next,
            request.word.starts_with(char::is_uppercase),
        ) {
            Some(candidate) => Decision::Replace(candidate),
            None if self.options.split_words && self.options.phrase_decoder => {
                if let Some(phrase) = self.decode_phrase(&lower, prev_ref, next) {
                    Decision::Phrase(phrase)
                } else if ru {
                    self.split_decision(&lower, next)
                } else {
                    Decision::NoOpinion
                }
            }
            None if ru => self.split_decision(&lower, next),
            None => Decision::NoOpinion,
        }
    }

    fn can_merge(&self, prev: &str, curr: &str, _context: &str) -> Option<String> {
        let prev_l = prev.to_lowercase();
        let curr_l = curr.to_lowercase();
        if prev_l.is_empty() || curr_l.is_empty() {
            return None;
        }
        let ru_prev = russian(&prev_l);
        let ru_curr = russian(&curr_l);
        let en_prev = prev_l.chars().all(|c| c.is_ascii_lowercase());
        let en_curr = curr_l.chars().all(|c| c.is_ascii_lowercase());
        let ru = ru_prev && ru_curr;
        let en = en_prev && en_curr;
        if !ru && !en {
            return None;
        }
        if !ru && self.options.russian_only {
            return None;
        }
        let merged = format!("{prev_l}{curr_l}");
        let merged_len = merged.chars().count();
        if !(4..=MAX_WORD_CHARS).contains(&merged_len) {
            return None;
        }
        let mem = self.memory.as_ref().and_then(|m| m.read().ok());
        if let Some(m) = mem.as_ref() {
            if m.is_protected(&prev_l) || m.is_protected(&curr_l) {
                return None;
            }
            if m.bigram_boost(&prev_l, &curr_l) > 0.0 {
                return None;
            }
        }
        // Never merge known phrases or bigrams.
        if self.pairs.get(&prev_l).is_some_and(|s| s.contains(&curr_l))
            || self.joined.contains_key(&merged)
        {
            return None;
        }
        // Safety guard: never merge two valid standalone words.
        if self.is_known_word(prev, &prev_l) && self.is_known_word(curr, &curr_l) {
            return None;
        }
        let pair_orig = format!("{prev_l} {curr_l}");
        if mem
            .as_ref()
            .is_some_and(|m| m.is_pair_suppressed(&pair_orig, &merged))
        {
            return None;
        }
        let valid_merged = self.frequency(&merged).unwrap_or(0) >= 50
            || (ru && merged_len >= 5 && self.russian.is_some_and(|d| d.check(&merged)))
            || (!ru && self.english_inflection_valid(&merged));
        valid_merged.then_some(merged)
    }

    fn layout_fix(&self, word: &str, allow_short: bool) -> Option<String> {
        let len = word.chars().count();
        let min_len = if allow_short { 2 } else { 3 };
        if len < min_len || len > MAX_WORD_CHARS {
            return None;
        }
        // Never touch words with digits, slashes, @, underscores, mixed camelCase, or short acronyms.
        if word
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '/' | '@' | '_' | '\\' | '-'))
        {
            return None;
        }
        let letters: Vec<char> = word.chars().filter(|c| c.is_alphabetic()).collect();
        if letters.iter().skip(1).any(|c| c.is_uppercase())
            && letters.iter().any(|c| c.is_lowercase())
        {
            return None;
        }
        if letters.len() <= 3 && !letters.is_empty() && letters.iter().all(|c| c.is_uppercase()) {
            return None;
        }
        let lower = word.to_lowercase();
        let mem = self.memory.as_ref().and_then(|m| m.read().ok());
        if mem.as_ref().is_some_and(|m| m.is_protected(&lower)) {
            return None;
        }
        // Boundary rule 1: if already a valid word in its current script, leave it alone.
        if self.is_known_word(word, &lower) {
            return None;
        }
        // Boundary rule 2: must cleanly map to the opposite script's alphabet.
        let converted = spatial::convert_layout(word)?;
        let conv_lower = converted.to_lowercase();
        let conv_ru = russian(&conv_lower);
        let conv_en = conv_lower.chars().all(|c| c.is_ascii_lowercase());
        if !conv_ru && !conv_en {
            return None;
        }
        if conv_en && self.options.russian_only {
            return None;
        }
        if mem
            .as_ref()
            .is_some_and(|m| m.is_pair_suppressed(&lower, &conv_lower))
        {
            return None;
        }
        // Boundary rule 3: target word must be a high-confidence known word.
        let freq = self.frequency(&conv_lower).unwrap_or(0);
        let conv_len = conv_lower.chars().count();
        let valid_target = match conv_len {
            0..=1 => false,
            2 => freq >= 5000,
            3 => freq >= 2000,
            _ => {
                freq >= 20
                    || (conv_ru && self.russian.is_some_and(|d| d.check(&conv_lower)))
                    || (conv_en && self.english_inflection_valid(&conv_lower))
            }
        };
        if !valid_target {
            return None;
        }
        // Boundary rule 4: do not hijack a confident same-layout typo (e.g. teh -> the, привт -> привет).
        let same_script_alpha = word.chars().all(|c| c.is_ascii_alphabetic())
            || word
                .chars()
                .all(|c| matches!(c, 'а'..='я' | 'ё' | 'А'..='Я' | 'Ё'));
        if !allow_short && same_script_alpha {
            let cap = word.starts_with(char::is_uppercase);
            if let Some(same_fix) = self.best_candidate(&lower, None, None, cap) {
                if same_fix.chars().count() >= 3 {
                    return None;
                }
            }
        }
        Some(converted)
    }
}

// ---------------------------------------------------------------------------
// Lexicon loading
// ---------------------------------------------------------------------------

fn add_text(entries: &mut Words, text: &str) {
    for line in text.lines() {
        add_line(entries, line);
    }
}

fn add_reader<R: BufRead>(entries: &mut Words, reader: R) {
    for line in reader.lines().map_while(Result::ok) {
        add_line(entries, &line);
    }
}

fn add_line(entries: &mut Words, line: &str) {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return;
    }
    let mut parts = line.split_whitespace();
    let Some(raw_word) = parts.next() else {
        return;
    };
    // Hunspell header line: word count.
    if raw_word.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    // Hunspell affix flags: word/FLAGS.
    let word = raw_word.split('/').next().unwrap_or(raw_word);
    let freq = parts
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .unwrap_or(1);
    add_word(entries, word, freq);
}

fn add_word(entries: &mut Words, word: &str, freq: u32) {
    let word = word.trim().to_lowercase();
    let len = word.chars().count();
    if len == 0 || len > MAX_WORD_CHARS {
        return;
    }
    if !word
        .chars()
        .all(|c| c.is_alphabetic() || c == '\'' || c == '-')
    {
        return;
    }
    let count = u64::from(freq.max(1));
    entries
        .entry(word)
        .and_modify(|f| *f = (*f).max(count))
        .or_insert(count);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(words: &[(&str, u32)], max_distance: usize) -> Dictionary {
        let mut entries = Words::new();
        for (w, freq) in words {
            add_word(&mut entries, w, *freq);
        }

        Dictionary {
            name: "test".into(),
            index: Map::from_iter(entries).expect("sorted unique words"),
            options: DictionaryConfig {
                max_distance,
                ..Default::default()
            },
            russian: None,
            pairs: HashMap::new(),
            joined: HashMap::new(),
            phrase_index: None,
            memory: None,
        }
    }

    fn req(word: &str) -> Request<'_> {
        Request { word, context: "" }
    }

    #[test]
    fn accepts_known_words_and_fixes_typos() {
        let d = dict(&[("hello", 100), ("world", 100), ("привет", 100)], 2);
        assert_eq!(d.decide(&req("hello")), Decision::Accept);
        assert_eq!(d.decide(&req("HELLO")), Decision::Accept);
        assert_eq!(d.decide(&req("helo")), Decision::Replace("hello".into()));
        assert_eq!(d.decide(&req("wrold")), Decision::Replace("world".into()));
        assert_eq!(d.decide(&req("привт")), Decision::Replace("привет".into()));
        assert_eq!(d.decide(&req("zzzz")), Decision::NoOpinion);
    }

    #[test]
    fn russian_inflections_and_accidental_repeats() {
        let d = Dictionary::new(
            "test",
            &DictionaryConfig {
                words: vec![],
                ..DictionaryConfig::default()
            },
        );
        for word in ["опечатки", "отпечатки", "видишь", "совсем"] {
            assert_eq!(d.decide(&req(word)), Decision::Accept);
        }
        for (word, expected) in [
            ("оопечатка", "опечатка"),
            ("опечтаки", "опечатки"),
            ("совесм", "совсем"),
        ] {
            assert_eq!(d.decide(&req(word)), Decision::Replace(expected.into()));
        }
    }

    #[test]
    fn russian_spacing_context_and_settings() {
        let mut d = Dictionary::new(
            "test",
            &DictionaryConfig {
                words: vec![],
                phrases: vec!["номер заказа".into()],
                ..Default::default()
            },
        );
        for word in [
            "Алматы",
            "деплой",
            "символами",
            "исправлениями",
            "здравствуйте",
            "чтобы",
            "сегодня",
            "сейчас",
            "КодАпи",
            "теst",
        ] {
            assert_eq!(d.decide(&req(word)), Decision::Accept, "{word}");
        }
        for (word, expected) in [
            ("прмвкт", "привет"),
            ("спачмбо", "спасибо"),
            ("ппмвет", "привет"),
            ("досбавь", "добавь"),
            ("наралакс", "параллакс"),
            ("паралакс", "параллакс"),
            ("номерзаказа", "номер заказа"),
            ("какдела", "как дела"),
            ("приветмир", "привет мир"),
            ("ялюблютебя", "я люблю тебя"),
            ("потомучто", "потому что"),
            ("написаные", "написанные"),
            ("символоми", "символами"),
            ("компьютр", "компьютер"),
            ("програмирование", "программирование"),
            ("здавствуйте", "здравствуйте"),
            ("привт", "привет"),
            ("можеш", "можешь"),
        ] {
            assert_eq!(
                d.decide(&req(word)),
                Decision::Replace(expected.into()),
                "{word}"
            );
        }
        let ctx = |context| Request {
            word: "делп",
            context,
        };
        assert_eq!(d.decide(&ctx("Ну как")), Decision::Replace("дела".into()));
        assert_eq!(d.decide(&ctx("важное")), Decision::Replace("дело".into()));
        d.options.use_context = false;
        assert_eq!(d.decide(&ctx("как")), Decision::NoOpinion);
        d.options.split_words = false;
        assert_eq!(d.decide(&req("какдела")), Decision::NoOpinion);
        d.options.russian_only = true;
        assert_eq!(d.decide(&req("teh")), Decision::Accept);
        d.options.missing_letters = false;
        assert_ne!(d.decide(&req("привт")), Decision::Replace("привет".into()));
    }

    #[test]
    fn neighboring_keys_rank_above_distant_substitutions() {
        assert!(adjacent('н', 'п') && adjacent('y', 'g'));
        assert!(adjacent('ж', 'д') && adjacent('e', 'r'));
        assert!(!adjacent('т', 'б') && !adjacent('q', 'p'));
        let en = dict(&[("test", 100), ("tost", 100)], 1);
        assert_eq!(en.decide(&req("trst")), Decision::Replace("test".into()));
        let ru = dict(&[("ветка", 100), ("ватка", 100)], 1);
        assert_eq!(ru.decide(&req("внтка")), Decision::Replace("ветка".into()));
    }

    #[test]
    fn respects_max_distance() {
        let d = dict(&[("hello", 100)], 1);
        assert_eq!(d.decide(&req("helo")), Decision::Replace("hello".into()));
        assert_eq!(d.decide(&req("hllo")), Decision::Replace("hello".into()));
        assert_eq!(d.decide(&req("hlo")), Decision::NoOpinion);
    }

    #[test]
    fn prefers_the_common_word_at_equal_distance() {
        let d = dict(&[("ак", 10), ("как", 1000)], 2);
        assert_eq!(d.decide(&req("аак")), Decision::Replace("как".into()));
        let d = dict(&[("the", 1000), ("ten", 10)], 2);
        assert_eq!(d.decide(&req("teh")), Decision::Replace("the".into()));
        let d = dict(&[("and", 1000), ("hadn", 10)], 2);
        assert_eq!(d.decide(&req("adn")), Decision::Replace("and".into()));
    }

    #[test]
    fn a_common_word_can_beat_a_closer_rare_one() {
        let d = dict(&[("пожалуста", 154), ("пожалуйста", 140_855)], 2);
        assert_eq!(
            d.decide(&req("пожелуста")),
            Decision::Replace("пожалуйста".into())
        );
    }

    #[test]
    fn a_slightly_more_common_word_does_not_beat_a_closer_one() {
        let d = dict(&[("receive", 18_100), ("believe", 403_874)], 2);
        assert_eq!(
            d.decide(&req("recieve")),
            Decision::Replace("receive".into())
        );
    }

    #[test]
    #[ignore = "microbenchmark: cargo test --release timing_dictionary -- --ignored --nocapture"]
    fn timing_dictionary() {
        let d = Dictionary::new(
            "test",
            &DictionaryConfig {
                words: vec![],
                ..Default::default()
            },
        );
        for word in [
            "привет",
            "досбавь",
            "наралакс",
            "привт",
            "паралакс",
            "опечтаки",
            "recieve",
            "привтмир",
            "сегодняхочудомой",
            "прмвкт",
        ] {
            let start = std::time::Instant::now();
            for _ in 0..60 {
                std::hint::black_box(d.decide(&req(word)));
            }
            eprintln!(
                "{word} {:?} {:?}",
                start.elapsed() / 60,
                d.decide(&req(word))
            );
        }
    }

    #[test]
    fn english_inflections_and_modern_ru_words_are_accepted() {
        let d = Dictionary::new(
            "test",
            &DictionaryConfig {
                words: vec![],
                ..Default::default()
            },
        );
        for word in ["телеграм", "скриншот", "нейросеть", "коммит", "репозиторий", "пофиксить"] {
            assert_eq!(d.decide(&req(word)), Decision::Accept, "{word}");
        }
        // Synthesized English inflections against bundled en_50k stems.
        let en = dict(&[("type", 500), ("run", 500), ("commit", 500), ("deploy", 500)], 2);
        for word in ["typing", "typed", "running", "committed", "deployed", "types"] {
            assert_eq!(en.decide(&req(word)), Decision::Accept, "{word}");
        }
    }

    #[test]
    fn distance_is_bounded() {
        assert_eq!(
            matcher(2).build_dfa("kitten").eval("sitten"),
            Distance::Exact(1)
        );
        assert!(matches!(
            matcher(2).build_dfa("kitten").eval("sitting"),
            Distance::AtLeast(_)
        ));
        assert_eq!(matcher(1).build_dfa("teh").eval("the"), Distance::Exact(1));
        assert_eq!(
            matcher(1).build_dfa("првиет").eval("привет"),
            Distance::Exact(1)
        );
    }
}
