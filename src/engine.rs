//! Text capture and the correction pipeline.

use crate::config::Correction as CorrectionConfig;
use crate::layout::{Layout, Stroke};
use crate::models::{Decision, Model, Request};

/// Keeps memory bounded even if a key is held down forever.
const MAX_BUFFER_CHARS: usize = 128;

#[derive(Debug, Default)]
pub struct WordBuffer {
    raw: String,
    /// Key strokes behind `raw` and how many characters each produced.
    strokes: Vec<(Stroke, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub word: String,
    /// Punctuation typed right after the word (`,.!?;:`), retyped unchanged.
    pub trailing: String,
    /// Characters actually typed since the last boundary, including the word.
    pub raw_chars: usize,
}

impl WordBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_text(&mut self, text: &str, stroke: Stroke) {
        let mut appended = 0;
        for c in text.chars() {
            if self.raw.chars().count() >= MAX_BUFFER_CHARS {
                break;
            }
            self.raw.push(c);
            appended += 1;
        }
        if appended > 0 {
            self.strokes.push((stroke, appended));
        }
    }

    pub fn backspace(&mut self) {
        if self.raw.pop().is_some() {
            if let Some((_, count)) = self.strokes.last_mut() {
                *count -= 1;
                if *count == 0 {
                    self.strokes.pop();
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.raw.clear();
        self.strokes.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Consume text and key history together, even for rejected tokens.
    /// Decode before splitting punctuation: e.g. US comma is Russian б.
    pub fn take_word(&mut self, alternate: Option<(&Layout, u32)>) -> Option<Token> {
        let Self { raw, strokes } = std::mem::take(self);
        let raw = if let Some((layout, group)) = alternate {
            let keys: Vec<_> = strokes.into_iter().map(|(stroke, _)| stroke).collect();
            layout.word_for_group(&keys, group)?
        } else {
            raw
        };
        let raw_chars = raw.chars().count();
        let word_end = raw.trim_end_matches(is_trailing_punctuation).len();
        let (word, trailing) = raw.split_at(word_end);
        let valid_plain = !word.is_empty() && word.chars().all(char::is_alphabetic);
        let valid_punct_split = split_internal_punctuation(word).is_some();
        if !valid_plain && !valid_punct_split {
            // Accept US tokens containing layout-mapped Cyrillic keys (e.g. `vj;tn`, `[kt,`, `j,otv`).
            if raw_chars >= 3
                && !raw.contains("..")
                && crate::models::dictionary::en_to_ru(&raw).is_some()
            {
                return Some(Token {
                    word: raw,
                    trailing: String::new(),
                    raw_chars,
                });
            }
            return None;
        }
        Some(Token {
            word: word.to_string(),
            trailing: trailing.to_string(),
            raw_chars,
        })
    }
}

fn is_trailing_punctuation(c: char) -> bool {
    matches!(c, ',' | '.' | ';' | ':' | '!' | '?')
}

fn is_internal_split_punct(c: char) -> bool {
    matches!(c, ',' | ';' | '!' | '?' | '.')
}

/// Match a single internal split punctuation separating two non-empty alphabetic halves.
fn split_internal_punctuation(word: &str) -> Option<(&str, char, &str)> {
    let mut found = None;
    for (idx, ch) in word.char_indices() {
        if is_internal_split_punct(ch) {
            if found.is_some() {
                return None;
            }
            found = Some((idx, ch));
        } else if !ch.is_alphabetic() {
            return None;
        }
    }
    let (idx, p) = found?;
    let left = &word[..idx];
    let right = &word[idx + p.len_utf8()..];
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, p, right))
}

fn is_double_cap(word: &str) -> bool {
    let mut chars = word.chars();
    let (Some(c0), Some(c1), Some(c2)) = (chars.next(), chars.next(), chars.next()) else {
        return false;
    };
    if !c0.is_uppercase() || !c1.is_uppercase() || !c2.is_lowercase() {
        return false;
    }
    // Must be at least 4 chars total and all remaining chars lowercase.
    chars.next().is_some() && chars.all(char::is_lowercase)
}

fn is_inverted_cap(word: &str) -> bool {
    let mut chars = word.chars();
    let Some(c0) = chars.next() else {
        return false;
    };
    if !c0.is_lowercase() {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    rest.len() >= 3 && rest.iter().all(|c| c.is_uppercase())
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn is_common_extension_or_tld(s: &str) -> bool {
    matches!(
        s,
        "com"
            | "org"
            | "net"
            | "ru"
            | "io"
            | "dev"
            | "app"
            | "ai"
            | "co"
            | "uk"
            | "de"
            | "rs"
            | "py"
            | "js"
            | "ts"
            | "md"
            | "txt"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "xml"
            | "html"
            | "css"
            | "sh"
            | "cpp"
            | "hpp"
            | "go"
            | "java"
            | "kt"
            | "png"
            | "jpg"
            | "svg"
            | "pdf"
            | "zip"
            | "tar"
            | "gz"
            | "exe"
            | "so"
            | "dll"
            | "cfg"
            | "conf"
            | "ini"
            | "log"
            | "lock"
            | "dic"
            | "aff"
    )
}

fn is_accepted(models: &[Box<dyn Model>], word: &str) -> bool {
    let req = Request { word, context: "" };
    for model in models {
        match model.decide(&req) {
            Decision::Accept => return true,
            Decision::NoOpinion => continue,
            Decision::Replace(_) | Decision::Phrase(_) => return false,
        }
    }
    false
}

/// Insert a missing space after a single internal punctuation mark between two words.
pub fn try_punctuation_spacing(
    models: &[Box<dyn Model>],
    config: &CorrectionConfig,
    word: &str,
) -> Option<Correction> {
    if !config.fix_punctuation_spacing {
        return None;
    }
    let (left, p, right) = split_internal_punctuation(word)?;
    if left.chars().count() < 2 || right.chars().count() < 2 || !same_script(left, right) {
        return None;
    }
    if p == '.' && is_common_extension_or_tld(&right.to_lowercase()) {
        return None;
    }
    if !is_accepted(models, left) || !is_accepted(models, right) {
        return None;
    }
    Some(Correction {
        original: word.to_string(),
        corrected: format!("{left}{p} {right}"),
        model: "punctuation".to_string(),
    })
}

/// Try merging two consecutive words separated by an accidental space.
pub fn try_merge(
    models: &[Box<dyn Model>],
    config: &CorrectionConfig,
    prev: &str,
    curr: &str,
    context: &str,
) -> Option<Correction> {
    if !config.merge_words {
        return None;
    }
    for model in models {
        if let Some(merged) = model.can_merge(prev, curr, context) {
            let corrected = if config.preserve_case {
                match_case(prev, &merged)
            } else {
                merged
            };
            return Some(Correction {
                original: format!("{prev} {curr}"),
                corrected,
                model: model.name().to_string(),
            });
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Correction {
    pub original: String,
    pub corrected: String,
    pub model: String,
}

/// Try converting a word typed on the wrong keyboard layout (QWERTY <-> ЙЦУКЕН).
pub fn try_layout_fix(
    models: &[Box<dyn Model>],
    config: &CorrectionConfig,
    word: &str,
    allow_short: bool,
) -> Option<Correction> {
    if !config.fix_layout {
        return None;
    }
    for model in models {
        if let Some(fixed) = model.layout_fix(word, allow_short) {
            return Some(Correction {
                original: word.to_string(),
                corrected: fixed,
                model: "layout".to_string(),
            });
        }
    }
    None
}

/// Run the configured model pipeline. The first decisive answer wins.
pub fn correct(
    models: &[Box<dyn Model>],
    config: &CorrectionConfig,
    word: &str,
    context: &str,
) -> Option<Correction> {
    let word = word.trim();
    let len = word.chars().count();
    if len < config.min_word_len || len > config.max_word_len {
        return None;
    }
    if !word.chars().all(char::is_alphabetic) {
        // First check if this is a wrong-layout Russian word (e.g. `vj;tn`, `[kt,`, `pyf.`, `j,otv`).
        if let Some(fixed) = try_layout_fix(models, config, word, false) {
            return Some(fixed);
        }
        let end = word.trim_end_matches(is_trailing_punctuation).len();
        if end > 0 && end < word.len() {
            let (base, trail) = word.split_at(end);
            if let Some(mut fixed) = try_layout_fix(models, config, base, false) {
                fixed.original = word.to_string();
                fixed.corrected.push_str(trail);
                return Some(fixed);
            }
        }
        if split_internal_punctuation(word).is_some() {
            return try_punctuation_spacing(models, config, word);
        }
        return None;
    }
    let double_cap = config.fix_double_caps && is_double_cap(word);
    let inverted_cap = config.fix_inverted_caps && is_inverted_cap(word);
    if double_cap || inverted_cap {
        let lower = word.to_lowercase();
        let request = Request {
            word: &lower,
            context,
        };
        for model in models {
            match model.decide(&request) {
                Decision::Accept => {
                    return Some(Correction {
                        original: word.to_string(),
                        corrected: capitalize(&lower),
                        model: "case".to_string(),
                    });
                }
                Decision::NoOpinion => continue,
                Decision::Replace(suggestion) => {
                    let s_lower = suggestion.trim().to_lowercase();
                    if !is_plausible(&lower, &s_lower) {
                        continue;
                    }
                    return Some(Correction {
                        original: word.to_string(),
                        corrected: capitalize(suggestion.trim()),
                        model: model.name().to_string(),
                    });
                }
                Decision::Phrase(_) => return None,
            }
        }
        return None;
    }
    let request = Request { word, context };
    for model in models {
        let decision = model.decide(&request);
        let phrase = matches!(decision, Decision::Phrase(_));
        match decision {
            Decision::Accept => return None,
            Decision::NoOpinion => continue,
            Decision::Replace(suggestion) | Decision::Phrase(suggestion) => {
                let corrected = if config.preserve_case {
                    match_case(word, suggestion.trim())
                } else {
                    suggestion.trim().to_string()
                };
                if !is_plausible(word, &corrected) && !(phrase && valid_phrase(word, &corrected)) {
                    crate::log_debug!(
                        "model {} suggested implausible {word:?} -> {:?}",
                        model.name(),
                        corrected
                    );
                    continue;
                }
                return Some(Correction {
                    original: word.to_string(),
                    corrected,
                    model: model.name().to_string(),
                });
            }
        }
    }
    // Fallback for wrong-layout words that didn't match any same-layout correction.
    try_layout_fix(models, config, word, false)
}

/// Keep the casing the user typed: lower stays lower, Capitalized stays
/// Capitalized, ALL CAPS stays upper. Mixed casing is left untouched.
pub fn match_case(original: &str, suggestion: &str) -> String {
    let letters: Vec<char> = original.chars().filter(|c| c.is_alphabetic()).collect();
    if letters.is_empty() {
        return suggestion.to_string();
    }
    if letters.iter().all(|c| c.is_lowercase()) {
        return suggestion.to_lowercase();
    }
    if letters.len() > 1 && letters.iter().all(|c| c.is_uppercase()) {
        return suggestion.to_uppercase();
    }
    if letters[0].is_uppercase() && letters[1..].iter().all(|c| c.is_lowercase()) {
        let mut chars = suggestion.chars();
        return match chars.next() {
            Some(first) => {
                first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
            }
            None => String::new(),
        };
    }
    suggestion.to_string()
}

fn valid_phrase(original: &str, corrected: &str) -> bool {
    use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder};
    use std::sync::OnceLock;
    static SINGLE_EDIT: OnceLock<LevenshteinAutomatonBuilder> = OnceLock::new();
    let ru = |s: &str| !s.is_empty() && s.chars().all(|c| matches!(c, 'а'..='я'|'ё'|'А'..='Я'|'Ё'));
    let en = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic());
    let parts_ok = (2..=4).contains(&corrected.split(' ').count())
        && ((ru(original) && corrected.split(' ').all(ru))
            || (en(original) && corrected.split(' ').all(en)));
    if !parts_ok {
        return false;
    }
    let joined = corrected.replace(' ', "").to_lowercase();
    let matcher = SINGLE_EDIT.get_or_init(|| LevenshteinAutomatonBuilder::new(1, true));
    matches!(
        matcher.build_dfa(&original.to_lowercase()).eval(joined),
        Distance::Exact(_)
    )
}

/// Multiple words are allowed only when restoring missing spaces.
pub fn is_plausible(original: &str, suggestion: &str) -> bool {
    let s = suggestion.trim();
    if s.is_empty() || s == original {
        return false;
    }
    if s.contains(' ') {
        return s
            .split(' ')
            .all(|part| !part.is_empty() && part.chars().all(char::is_alphabetic))
            && s.replace(' ', "") == original;
    }
    let len = s.chars().count();
    if !(2..=64).contains(&len) || !s.chars().any(char::is_alphabetic) {
        return false;
    }
    if !s
        .chars()
        .all(|c| c.is_alphabetic() || c == '\'' || c == '-')
    {
        return false;
    }
    let original_len = original.chars().count();
    let (short, long) = if original_len < len {
        (original_len, len)
    } else {
        (len, original_len)
    };
    if long > short.saturating_mul(2) + 1 {
        return false;
    }
    same_script(original, s)
}

/// Cheap script guard: latin words stay latin, cyrillic stays cyrillic.
fn same_script(a: &str, b: &str) -> bool {
    let cyrillic = |s: &str| s.chars().any(|c| ('\u{0400}'..='\u{04ff}').contains(&c));
    let latin = |s: &str| s.chars().any(|c| c.is_ascii_alphabetic());
    if cyrillic(a) && !cyrillic(b) {
        return false;
    }
    if latin(a) && !latin(b) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Request;

    fn cfg() -> CorrectionConfig {
        CorrectionConfig::default()
    }

    struct Fixed(&'static str, Decision);

    impl Model for Fixed {
        fn name(&self) -> &str {
            self.0
        }
        fn decide(&self, _req: &Request) -> Decision {
            self.1.clone()
        }
    }

    #[test]
    fn buffer_tracks_typing_and_backspace() {
        let mut b = WordBuffer::new();
        let type_text = |b: &mut WordBuffer, text: &str| b.push_text(text, Stroke::default());
        type_text(&mut b, "helo");
        type_text(&mut b, "o");
        let token = b.take_word(None).unwrap();
        assert_eq!(token.word, "heloo");
        assert_eq!(token.raw_chars, 5);

        assert_eq!(b.take_word(None), None);

        type_text(&mut b, "abc");
        b.backspace();
        type_text(&mut b, "d");
        let token = b.take_word(None).unwrap();
        assert_eq!(token.word, "abd");
        assert_eq!(token.raw_chars, 3);

        type_text(&mut b, "hello,");
        let token = b.take_word(None).unwrap();
        assert_eq!(token.word, "hello");
        assert_eq!(token.trailing, ",");
        assert_eq!(token.raw_chars, 6);

        type_text(&mut b, "ab1");
        assert_eq!(
            b.take_word(None),
            None,
            "tokens with inner non-letters are skipped"
        );
    }

    #[test]
    fn buffer_is_bounded() {
        let mut b = WordBuffer::new();
        b.push_text(&"a".repeat(1000), Stroke::default());
        assert_eq!(b.take_word(None).unwrap().raw_chars, MAX_BUFFER_CHARS);
    }

    #[test]
    fn case_is_preserved() {
        assert_eq!(match_case("helo", "hello"), "hello");
        assert_eq!(match_case("Helo", "hello"), "Hello");
        assert_eq!(match_case("HELO", "hello"), "HELLO");
        assert_eq!(match_case("HeLo", "hello"), "hello");
    }

    #[test]
    fn implausible_suggestions_are_rejected() {
        assert!(!is_plausible("helo", "helo"));
        assert!(!is_plausible("helo", ""));
        assert!(!is_plausible("helo", "hello world"));
        assert!(is_plausible("Какдела", "Как дела"));
        assert!(valid_phrase("Привтмир", "Привет мир"));
        assert!(!is_plausible("Привтмир", "Привет мир"));
        assert!(!valid_phrase("привтмир", "привет маг"));
        assert!(!valid_phrase("привтмир", "привет  мир"));
        assert!(!valid_phrase("привтмир", "привет mir"));
        assert!(!is_plausible("какдела", "как  дела"));
        assert!(!is_plausible("какдела", "как дела!"));
        assert!(!is_plausible("helo", "привет"));
        assert!(!is_plausible("helo", "h"));
        assert!(is_plausible("helo", "hello"));
    }

    #[test]
    fn pipeline_stops_at_first_decisive_model() {
        let models: Vec<Box<dyn Model>> = vec![
            Box::new(Fixed("a", Decision::NoOpinion)),
            Box::new(Fixed("b", Decision::Replace("hello".into()))),
            Box::new(Fixed("c", Decision::Accept)),
        ];
        let c = correct(&models, &cfg(), "helo", "").unwrap();
        assert_eq!(c.corrected, "hello");
        assert_eq!(c.model, "b");

        let accepting: Vec<Box<dyn Model>> = vec![Box::new(Fixed("a", Decision::Accept))];
        assert!(correct(&accepting, &cfg(), "hello", "").is_none());

        let short: Vec<Box<dyn Model>> = vec![Box::new(Fixed("a", Decision::Replace("hi".into())))];
        assert!(
            correct(&short, &cfg(), "h", "").is_none(),
            "below min_word_len"
        );
    }
}
