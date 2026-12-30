//! Comprehensive end-to-end scenario tests covering spacing, punctuation,
//! capitalization, physical typos, context, adaptive memory, and config toggles.

use crate::config::{Config, Correction, DictionaryConfig, MemoryConfig};
use crate::engine::{self, WordBuffer};
use crate::layout::Stroke;
use crate::memory::UserMemory;
use crate::models::{self, Model};
use std::sync::{Arc, OnceLock, RwLock};

fn bundled_config() -> Config {
    let mut cfg = Config::default();
    if let Some(crate::config::ModelConfig::Dictionary(d)) = cfg.model.get_mut("dictionary") {
        d.words.clear(); // keep tests hermetic regardless of system hunspell files
    }
    cfg
}

fn shared_models() -> &'static Vec<Box<dyn Model>> {
    static MODELS: OnceLock<Vec<Box<dyn Model>>> = OnceLock::new();
    MODELS.get_or_init(|| models::build_pipeline(&bundled_config()))
}

fn dict_only(dict_cfg: DictionaryConfig) -> Vec<Box<dyn Model>> {
    vec![Box::new(models::dictionary::Dictionary::new(
        "dictionary",
        &dict_cfg,
    ))]
}

fn dict_with_memory(mem: Arc<RwLock<UserMemory>>) -> Vec<Box<dyn Model>> {
    let cfg = DictionaryConfig {
        words: vec![],
        ..Default::default()
    };
    vec![Box::new(
        models::dictionary::Dictionary::new_with_memory("dictionary", &cfg, Some(mem)),
    )]
}

fn check(word: &str) -> Option<String> {
    engine::correct(shared_models(), &Correction::default(), word, "").map(|c| c.corrected)
}

fn check_ctx(word: &str, context: &str) -> Option<String> {
    engine::correct(shared_models(), &Correction::default(), word, context).map(|c| c.corrected)
}

fn check_merge(prev: &str, curr: &str, context: &str) -> Option<String> {
    engine::try_merge(shared_models(), &Correction::default(), prev, curr, context)
        .map(|c| c.corrected)
}

#[test]
fn scenario_accidental_space_merging() {
    // Positive Russian splits.
    for (prev, curr, expected) in [
        ("при", "вет", "привет"),
        ("се", "годня", "сегодня"),
        ("спа", "сибо", "спасибо"),
        ("компь", "ютер", "компьютер"),
        ("При", "вет", "Привет"),
    ] {
        assert_eq!(
            check_merge(prev, curr, "").as_deref(),
            Some(expected),
            "merge {prev} + {curr}"
        );
    }
    // Positive English splits.
    for (prev, curr, expected) in [("to", "gether", "together"), ("compu", "ter", "computer")] {
        assert_eq!(
            check_merge(prev, curr, "").as_deref(),
            Some(expected),
            "merge {prev} + {curr}"
        );
    }
    // Negative safety guards: never merge two valid standalone words or known bigrams.
    for (prev, curr) in [
        ("на", "стол"),
        ("в", "дом"),
        ("как", "дела"),
        ("не", "знаю"),
        ("to", "be"),
        ("in", "the"),
        ("import", "ant"),
    ] {
        assert_eq!(
            check_merge(prev, curr, ""),
            None,
            "should NOT merge {prev} + {curr}"
        );
    }
    // Config toggle disables merging.
    let disabled = Correction {
        merge_words: false,
        ..Default::default()
    };
    assert_eq!(
        engine::try_merge(shared_models(), &disabled, "при", "вет", ""),
        None
    );
}

#[test]
fn scenario_missing_space_splitting() {
    for (typed, expected) in [
        ("какдела", "как дела"),
        ("привтмир", "привет мир"),
        ("незнаю", "не знаю"),
        ("доброеутро", "доброе утро"),
        ("потомучто", "потому что"),
        ("сегодняхочудомой", "сегодня хочу домой"),
        ("Какдела", "Как дела"),
        ("ПРИВЕТМИР", "ПРИВЕТ МИР"),
        ("helloworld", "hello world"),
        ("goodmorning", "good morning"),
    ] {
        assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
    }
    // Config toggle disables splitting.
    let no_split = dict_only(DictionaryConfig {
        words: vec![],
        split_words: false,
        ..Default::default()
    });
    assert_eq!(
        engine::correct(&no_split, &Correction::default(), "какдела", ""),
        None
    );
}

#[test]
fn scenario_missing_space_after_punctuation() {
    // WordBuffer accepts single internal split punctuation.
    let mut b = WordBuffer::new();
    b.push_text("привет,мир", Stroke::default());
    assert_eq!(b.take_word(None).unwrap().word, "привет,мир");
    b.push_text("google.com", Stroke::default());
    assert_eq!(b.take_word(None).unwrap().word, "google.com");
    // Multi-punct, slashes, digits, emails still rejected.
    for rejected in ["a..b", "foo/bar", "user@host", "ab1", "10:30", "v1.2"] {
        b.push_text(rejected, Stroke::default());
        assert_eq!(b.take_word(None), None, "buffer should reject {rejected}");
    }

    // Positive fixes.
    for (typed, expected) in [
        ("привет,мир", "привет, мир"),
        ("дела?норм", "дела? норм"),
        ("привет!как", "привет! как"),
        ("привет.как", "привет. как"),
        ("hello,world", "hello, world"),
    ] {
        assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
    }
    // Negative safety guards: domains, source files, config files.
    for untouched in [
        "google.com",
        "example.org",
        "main.rs",
        "config.toml",
        "data.json",
        "script.py",
        "index.html",
        "archive.zip",
    ] {
        assert_eq!(check(untouched), None, "should NOT split {untouched}");
    }
    // Config toggle.
    let disabled = Correction {
        fix_punctuation_spacing: false,
        ..Default::default()
    };
    assert_eq!(
        engine::correct(shared_models(), &disabled, "привет,мир", ""),
        None
    );
}

#[test]
fn scenario_double_and_inverted_caps() {
    // Double Shift at start.
    for (typed, expected) in [
        ("ПРивет", "Привет"),
        ("СПасибо", "Спасибо"),
        ("HEllo", "Hello"),
        ("ПРивт", "Привет"),
    ] {
        assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
    }
    // Inverted Caps Lock + Shift.
    for (typed, expected) in [("пРИВЕТ", "Привет"), ("hELLO", "Hello")] {
        assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
    }
    // Mixed/brand/acronym words must stay untouched.
    for untouched in [
        "КодАпи", "iPhone", "MacBook", "GitHub", "iOS", "HTTP", "ПРИВЕТ", "HELLO", "API",
    ] {
        assert_eq!(check(untouched), None, "should NOT touch {untouched}");
    }
    // Config toggles.
    let no_double = Correction {
        fix_double_caps: false,
        ..Default::default()
    };
    assert_eq!(
        engine::correct(shared_models(), &no_double, "ПРивет", ""),
        None
    );
    let no_inverted = Correction {
        fix_inverted_caps: false,
        ..Default::default()
    };
    assert_eq!(
        engine::correct(shared_models(), &no_inverted, "пРИВЕТ", ""),
        None
    );
}

#[test]
fn scenario_physical_typos_and_morphology() {
    for (typed, expected) in [
        ("привт", "привет"),
        ("првиет", "привет"),
        ("прмвкт", "привет"),
        ("спачмбо", "спасибо"),
        ("ппмвет", "привет"),
        ("оопечатка", "опечатка"),
        ("опечтаки", "опечатки"),
        ("совесм", "совсем"),
        ("досбавь", "добавь"),
        ("наралакс", "параллакс"),
        ("паралакс", "параллакс"),
        ("компьютр", "компьютер"),
        ("програмирование", "программирование"),
        ("здавствуйте", "здравствуйте"),
        ("можеш", "можешь"),
        ("teh", "the"),
        ("recieve", "receive"),
        ("wrold", "world"),
    ] {
        assert_eq!(check(typed).as_deref(), Some(expected), "{typed}");
    }
}

#[test]
fn scenario_context_disambiguation_and_toggle() {
    assert_eq!(check_ctx("делп", "Ну как").as_deref(), Some("дела"));
    assert_eq!(check_ctx("делп", "важное").as_deref(), Some("дело"));

    let no_ctx = dict_only(DictionaryConfig {
        words: vec![],
        use_context: false,
        ..Default::default()
    });
    assert_eq!(
        engine::correct(&no_ctx, &Correction::default(), "делп", "как"),
        None
    );
}

#[test]
fn scenario_adaptive_memory_lifecycle() {
    let mem = Arc::new(RwLock::new(UserMemory::empty(MemoryConfig {
        enabled: true,
        learn_threshold: 2.0,
        half_life_steps: 200.0,
        half_life_days: 30.0,
        max_words: 100,
        max_bigrams: 100,
    })));
    let models = dict_with_memory(Arc::clone(&mem));
    let cfg = Correction::default();

    // Before rejection, typo gets corrected.
    assert_eq!(
        engine::correct(&models, &cfg, "привт", "")
            .map(|c| c.corrected)
            .as_deref(),
        Some("привет")
    );
    // One rejection immediately suppresses in-session fighting.
    mem.write().unwrap().record_rejection("привт", "привет");
    assert_eq!(engine::correct(&models, &cfg, "привт", ""), None);
    // Self-correction reverses protection.
    mem.write()
        .unwrap()
        .record_self_correction("привт", "привет", None);
    assert_eq!(
        engine::correct(&models, &cfg, "привт", "")
            .map(|c| c.corrected)
            .as_deref(),
        Some("привет")
    );
    // When disabled, rejections have no effect.
    mem.write().unwrap().set_config(MemoryConfig {
        enabled: false,
        ..Default::default()
    });
    mem.write().unwrap().record_rejection("привт", "привет");
    assert_eq!(
        engine::correct(&models, &cfg, "привт", "")
            .map(|c| c.corrected)
            .as_deref(),
        Some("привет")
    );
}

#[test]
fn scenario_false_positive_protection() {
    for valid in [
        "телеграм",
        "скриншот",
        "нейросеть",
        "коммит",
        "репозиторий",
        "пофиксить",
        "автозамена",
        "опечатки",
        "деплой",
        "Алматы",
        "КодАпи",
        "теst",
        "typing",
        "running",
        "committed",
        "deployed",
    ] {
        assert_eq!(check(valid), None, "false positive on valid word {valid}");
    }
}

#[test]
fn scenario_wrong_layout_conversion_and_boundaries() {
    // Positive EN -> RU conversions (including punctuation-mapped Cyrillic letters).
    for (typed, expected) in [
        ("ghbdtn", "привет"),
        ("Ghbdtn", "Привет"),
        ("GHBDTN", "ПРИВЕТ"),
        ("vj;tn", "может"),
        ("[kt,", "хлеб"),
        ("j,otv", "общем"),
        ("pyf.", "знаю"),
        ("rfr", "как"),
        ("ltkf", "дела"),
        ("ghbdtn,", "привет,"),
    ] {
        assert_eq!(check(typed).as_deref(), Some(expected), "EN->RU {typed}");
    }
    // Positive RU -> EN conversions.
    for (typed, expected) in [("руддщ", "hello"), ("цщкдв", "world"), ("Руддщ", "Hello")] {
        assert_eq!(check(typed).as_deref(), Some(expected), "RU->EN {typed}");
    }
    // Same-layout typos MUST stay in their own layout.
    assert_eq!(check("teh").as_deref(), Some("the"));
    assert_eq!(check("привт").as_deref(), Some("привет"));
    // Strict boundary guards: valid words, short words, acronyms, camelCase, code/files, gibberish.
    for untouched in [
        "put",
        "cat",
        "git",
        "rust",
        "linux",
        "hello",
        "test",
        "yt",
        "cd",
        "ls",
        "rm",
        "ok",
        "go",
        "API",
        "SQL",
        "URL",
        "iPhone",
        "GitHub",
        "main.rs",
        "google.com",
        "зкшмуе",
    ] {
        assert_eq!(check(untouched), None, "should NOT switch layout for {untouched}");
    }
    // Retroactive short-word conversion (only allowed right before a confirmed wrong-layout word).
    assert_eq!(
        engine::try_layout_fix(shared_models(), &Correction::default(), "yt", true)
            .map(|c| c.corrected)
            .as_deref(),
        Some("не")
    );
    // Config toggle disables layout fixing.
    let disabled = Correction {
        fix_layout: false,
        ..Default::default()
    };
    assert_eq!(engine::correct(shared_models(), &disabled, "ghbdtn", ""), None);
    // WordBuffer accepts US keys mapping to Cyrillic letters.
    let mut b = WordBuffer::new();
    for raw in ["vj;tn", "[kt,"] {
        b.push_text(raw, Stroke::default());
        assert_eq!(b.take_word(None).unwrap().word, raw);
    }
    // `pyf.` splits cleanly into word + trailing `.`, and `engine::correct` handles full `pyf.`.
    assert_eq!(check("pyf.").as_deref(), Some("знаю"));
}
