//! Bounded word-sequence search inspired by Google's public Gboard decoder
//! description. The weights are local heuristics, not Google model parameters.
//! https://research.google/blog/the-machine-intelligence-behind-gboard/
use super::{adjacent, matcher, spatial, Dictionary};
use fst::{IntoStreamer, Set, Streamer};
use std::collections::HashSet;

const WIDTH: usize = 6;
const MAX_WORDS: usize = 4;

#[derive(Default, Clone)]
struct Path {
    words: Vec<String>,
    score: f64,
    edited: bool,
}

fn offer(beam: &mut Vec<Path>, path: Path) {
    if let Some(i) = beam.iter().position(|p| p.words == path.words) {
        if beam[i].score >= path.score {
            return;
        }
        beam.remove(i);
    }
    let rank = beam.partition_point(|p| p.score >= path.score);
    if rank < WIDTH {
        beam.insert(rank, path);
        beam.truncate(WIDTH);
    }
}

impl Dictionary {
    pub(super) fn decode_phrase(
        &self,
        input: &str,
        prev_context: Option<&str>,
        context: Option<&HashSet<String>>,
    ) -> Option<String> {
        let index = self.phrase_index.as_ref()?;
        let mut offsets: Vec<_> = input.char_indices().map(|(i, _)| i).collect();
        let n = offsets.len();
        if n < 7 {
            return None;
        }
        let mem = self.memory.as_ref().and_then(|m| m.read().ok());
        offsets.push(input.len());
        let mut paths = vec![Vec::<Path>::new(); n + 1];
        paths[0].push(Path::default());
        for start in 0..n {
            let (before, after) = paths.split_at_mut(start + 1);
            let beam = &before[start];
            if beam.is_empty() {
                continue;
            }
            for end in start + 3..=n {
                if n - end == 1 || n - end == 2 {
                    continue;
                }
                let span = &input[offsets[start]..offsets[end]];
                let out = &mut after[end - start - 1];
                // Exact units may be words or phrases. Never invent a short
                // standalone particle just to segment a rare unknown word.
                if self.frequency(span).unwrap_or(0) >= 1000 {
                    self.extend_paths(beam, out, span, prev_context, context, mem.as_deref(), 0.0);
                }
                if let Some(phrase) = self.joined.get(span) {
                    self.extend_paths(beam, out, phrase, prev_context, context, mem.as_deref(), 0.0);
                    continue;
                }
                // Permit one typo only inside a known collocation. Searching
                // arbitrary approximate fragments produces many false splits.
                if end - start < 7
                    || self.options.max_distance == 0
                    || beam.iter().all(|p| p.edited)
                {
                    continue;
                }
                let query = matcher(1).build_dfa(span);
                let mut hits = index.search(&query).into_stream();
                while let Some(bytes) = hits.next() {
                    let key = std::str::from_utf8(bytes).expect("UTF-8 phrases");
                    if !self.options.missing_letters && key.chars().count() > end - start {
                        continue;
                    }
                    let cost = edit_cost(span, key);
                    self.extend_paths(
                        beam,
                        out,
                        &self.joined[key],
                        prev_context,
                        context,
                        mem.as_deref(),
                        cost,
                    );
                }
            }
        }
        let mut finalists = paths[n].iter().filter(|p| p.words.len() >= 2);
        let best = finalists.next()?;
        if finalists
            .next()
            .is_some_and(|p| best.score - p.score < self.options.min_margin)
        {
            return None;
        }
        Some(best.words.join(" "))
    }

    #[allow(clippy::too_many_arguments)]
    fn extend_paths(
        &self,
        beam: &[Path],
        out: &mut Vec<Path>,
        unit: &str,
        prev_context: Option<&str>,
        context: Option<&HashSet<String>>,
        mem: Option<&crate::memory::UserMemory>,
        cost: f64,
    ) {
        for prefix in beam {
            if prefix.edited && cost > 0.0
                || prefix.words.len() + unit.split_whitespace().count() > MAX_WORDS
            {
                continue;
            }
            let mut path = prefix.clone();
            path.score -= cost;
            path.edited |= cost > 0.0;
            for word in unit.split_whitespace() {
                // Log-frequency language cost and preceding-word evidence.
                let prev_word = path.words.last().map(String::as_str).or(prev_context);
                let expected = if path.words.is_empty() {
                    context
                } else {
                    path.words.last().and_then(|p| self.pairs.get(p))
                };
                if self.options.use_context && expected.is_some_and(|set| set.contains(word)) {
                    path.score += 1.3;
                }
                if let Some(m) = mem {
                    if let Some(p) = prev_word {
                        path.score += m.bigram_boost(p, word);
                    }
                    path.score += m.unigram_boost(word);
                }
                let freq = self.frequency(word).unwrap_or(1) as f64;
                path.score += 0.25 * freq.log10().min(5.0) - 2.6;
                path.words.push(word.to_owned());
            }
            offer(out, path);
        }
    }
}

// A physical keyboard supplies key centres, not touch coordinates. Penalize
// squared distances in key-width units, following the Gaussian spatial model.
pub(super) fn two_key_score(typed: &[char], candidate: &[char]) -> Option<f64> {
    let mut changes = 0;
    let mut squared = 0;
    for (&a, &b) in typed.iter().zip(candidate) {
        if a == b {
            continue;
        }
        if !adjacent(a, b) {
            return None;
        }
        let (x, y) = super::position(a)?;
        let (u, v) = super::position(b)?;
        squared += (x - u).pow(2) + 16 * (y - v).pow(2);
        changes += 1;
    }
    (changes == 2).then_some(2.0 - f64::from(squared) / 32.0)
}

fn edit_cost(input: &str, key: &str) -> f64 {
    let mut ib = ['\0'; spatial::MAX_STACK_CHARS];
    let mut kb = ['\0'; spatial::MAX_STACK_CHARS];
    let il = spatial::fill_chars(input, &mut ib);
    let kl = spatial::fill_chars(key, &mut kb);
    spatial::weighted_edit_cost(&ib[..il], &kb[..kl])
}

pub(super) fn index<'a>(keys: impl Iterator<Item = &'a String>) -> Set<Vec<u8>> {
    let mut keys: Vec<_> = keys.collect();
    keys.sort_unstable();
    Set::from_iter(keys).expect("sorted unique phrases")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Correction, DictionaryConfig},
        engine,
        models::Model,
    };

    #[test]
    fn longer_context_breaks_a_bigram_tie() {
        use crate::models::{Decision, Request};
        let d = Dictionary::new(
            "test",
            &DictionaryConfig {
                bundled: false,
                words: vec![],
                phrases: vec![
                    "как идут дела".into(),
                    "они ведут дело".into(),
                    "пусть ведут дела".into(),
                ],
                ..Default::default()
            },
        );
        let check = |context| {
            d.decide(&Request {
                word: "делп",
                context,
            })
        };
        assert_eq!(check("они ведут"), Decision::Replace("дело".into()));
        assert_eq!(check("ну пусть ведут"), Decision::Replace("дела".into()));
    }

    #[test]
    fn respects_settings_and_abstains_on_ambiguous_splits() {
        use crate::models::{Decision, Request};
        let options = DictionaryConfig {
            bundled: false,
            phrase_decoder: true,
            words: vec![],
            phrases: vec![
                "привет мир".into(),
                "первый дом".into(),
                "первый том".into(),
            ],
            ..Default::default()
        };
        let mut d = Dictionary::new("test", &options);
        let req = Request {
            word: "привтмир",
            context: "",
        };
        assert_eq!(d.decode_phrase("первыйфом", None, None), None);
        assert_eq!(
            d.decode_phrase("первыйзом", None, None).as_deref(),
            Some("первый дом")
        );
        assert_eq!(d.decide(&req), Decision::Phrase("привет мир".into()));
        d.options.missing_letters = false;
        assert_eq!(d.decide(&req), Decision::NoOpinion);
        d.options.missing_letters = true;
        d.options.max_distance = 0;
        assert_eq!(d.decide(&req), Decision::NoOpinion);
        d.options.max_distance = 2;
        d.options.split_words = false;
        assert_eq!(d.decide(&req), Decision::NoOpinion);
        d.options.split_words = true;
        d.options.phrase_decoder = false;
        assert_eq!(d.decide(&req), Decision::NoOpinion);
    }

    #[test]
    fn correct_spelling_and_spacing_together() {
        let options = DictionaryConfig {
            phrase_decoder: true,
            words: vec![],
            phrases: vec!["номер заказа".into()],
            ..Default::default()
        };
        let models: Vec<Box<dyn Model>> = vec![Box::new(Dictionary::new("test", &options))];
        let check =
            |word| engine::correct(&models, &Correction::default(), word, "").map(|c| c.corrected);
        for (typed, expected) in [
            ("Привтмир", "Привет мир"),
            ("какдлеа", "как дела"),
            ("добореутро", "доброе утро"),
            ("номерзакза", "номер заказа"),
            ("сегодняхочудомой", "сегодня хочу домой"),
            ("ПРИВЕТКАКДЕЛА", "ПРИВЕТ КАК ДЕЛА"),
            ("спасибоболшое", "спасибо большое"),
        ] {
            assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
        }
        for word in [
            "привет",
            "приветствие",
            "параллакс",
            "сегодня",
            "Алматы",
            "достопримечательности",
            "самостоятельно",
            "программирование",
            "электричество",
        ] {
            assert_eq!(check(word), None, "{word}");
        }
    }
}
