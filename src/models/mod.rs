//! Pluggable correction models.
//!
//! A model receives one typed word plus a little context and answers
//! `Accept` (the word is fine), `Replace(word)` or `NoOpinion` (let the next
//! model decide). Models are configured in the `[model.<name>]` tables and
//! ordered in `correction.models`.

pub mod command;
pub mod dictionary;
pub mod llm;

use crate::config::{Config, ModelConfig};
use crate::memory::UserMemory;
use std::sync::{Arc, RwLock};

pub struct Request<'a> {
    pub word: &'a str,
    pub context: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Accept,
    Replace(String),
    /// Local decoder only. Spacing and at most one character edit.
    Phrase(String),
    NoOpinion,
}

pub trait Model: Send + Sync {
    fn name(&self) -> &str;
    fn decide(&self, request: &Request<'_>) -> Decision;
    /// Suggest merging two consecutive words split by an accidental space.
    fn can_merge(&self, _prev: &str, _curr: &str, _context: &str) -> Option<String> {
        None
    }
    /// Suggest converting a word typed on the wrong keyboard layout (QWERTY <-> ЙЦУКЕН).
    fn layout_fix(&self, _word: &str, _allow_short: bool) -> Option<String> {
        None
    }
}

pub fn build_one(name: &str, config: &ModelConfig) -> Box<dyn Model> {
    build_one_with_memory(name, config, None)
}

pub fn build_one_with_memory(
    name: &str,
    config: &ModelConfig,
    memory: Option<Arc<RwLock<UserMemory>>>,
) -> Box<dyn Model> {
    match config {
        ModelConfig::Dictionary(c) => {
            Box::new(dictionary::Dictionary::new_with_memory(name, c, memory))
        }
        ModelConfig::Command(c) => Box::new(command::CommandModel::new(name, c)),
        ModelConfig::Llm(c) => Box::new(llm::LlmModel::new(name, c)),
    }
}

/// Models in pipeline order, skipping unknown or disabled entries.
#[cfg(test)]
pub fn build_pipeline(config: &Config) -> Vec<Box<dyn Model>> {
    build_pipeline_with_memory(config, None)
}

pub fn build_pipeline_with_memory(
    config: &Config,
    memory: Option<Arc<RwLock<UserMemory>>>,
) -> Vec<Box<dyn Model>> {
    let mut models = Vec::new();
    for name in &config.correction.models {
        let Some(model_config) = config.model.get(name) else {
            crate::log_warn!("correction.models references unknown model '{name}'");
            continue;
        };
        if !model_config.enabled() {
            crate::log_warn!("model '{name}' is in the pipeline but disabled");
            continue;
        }
        models.push(build_one_with_memory(name, model_config, memory.clone()));
    }
    models
}

/// Strip decorations a model may add around a single word.
pub(crate) fn clean_word(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\''
                | '`'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '.'
                | ','
                | ':'
                | ';'
                | '!'
                | '?'
        )
    });
    if trimmed.is_empty() || trimmed.split_whitespace().count() != 1 {
        return None;
    }
    Some(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_model_output() {
        assert_eq!(clean_word(" hello "), Some("hello".into()));
        assert_eq!(clean_word("\"привет\"."), Some("привет".into()));
        assert_eq!(clean_word("hello world"), None);
        assert_eq!(clean_word("  "), None);
    }
}
