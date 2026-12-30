//! Model backed by any OpenAI-compatible chat completion endpoint.
//!
//! HTTP is done through the system `curl` so TinyTypeCorrect needs no TLS
//! stack of its own and stays small.

use super::{clean_word, Decision, Model, Request};
use crate::config::LlmConfig;
use crate::util::run_with_input;
use serde_json::{json, Map, Value};
use std::time::Duration;

pub struct LlmModel {
    name: String,
    config: LlmConfig,
}

impl LlmModel {
    pub fn new(name: &str, config: &LlmConfig) -> Self {
        Self {
            name: name.to_string(),
            config: config.clone(),
        }
    }

    fn request_body(&self, request: &Request<'_>) -> String {
        let mut root = Map::new();
        root.insert("stream".into(), Value::Bool(false));
        if !self.config.model.is_empty() {
            root.insert("model".into(), Value::String(self.config.model.clone()));
        }
        root.insert("temperature".into(), json!(self.config.temperature));
        root.insert("max_tokens".into(), json!(32));
        let user = if self.config.send_context && !request.context.is_empty() {
            format!("word: {}\ncontext: {}", request.word, request.context)
        } else {
            format!("word: {}", request.word)
        };
        root.insert(
            "messages".into(),
            json!([
                {"role": "system", "content": self.config.prompt},
                {"role": "user", "content": user}
            ]),
        );
        Value::Object(root).to_string()
    }
}

impl Model for LlmModel {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide(&self, request: &Request<'_>) -> Decision {
        if self.config.base_url.trim().is_empty() {
            return Decision::NoOpinion;
        }
        let timeout_ms = self.config.timeout_ms.max(1);
        let body = self.request_body(request);
        let mut args: Vec<String> = vec![
            "-sS".into(),
            "--max-time".into(),
            timeout_ms.div_ceil(1000).to_string(),
            "-H".into(),
            "Content-Type: application/json".into(),
            "--data-binary".into(),
            "@-".into(),
        ];
        if !self.config.api_key_env.is_empty() {
            match std::env::var(&self.config.api_key_env) {
                Ok(key) if !key.is_empty() => {
                    args.push("-H".into());
                    args.push(format!("Authorization: Bearer {key}"));
                }
                _ => crate::log_warn!(
                    "model '{}': environment variable {} is not set",
                    self.name,
                    self.config.api_key_env
                ),
            }
        }
        args.push(self.config.base_url.clone());

        let timeout = Duration::from_millis(timeout_ms + 1000);
        match run_with_input("curl", &args, body.as_bytes(), timeout) {
            Ok(out) if out.success => {
                parse_response(request.word, &String::from_utf8_lossy(&out.stdout))
            }
            Ok(out) => {
                crate::log_warn!(
                    "model '{}': curl failed: {}",
                    self.name,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                Decision::NoOpinion
            }
            Err(err) => {
                crate::log_warn!("model '{}': {err:#}", self.name);
                Decision::NoOpinion
            }
        }
    }
}

fn parse_response(original: &str, stdout: &str) -> Decision {
    let Ok(value) = serde_json::from_str::<Value>(stdout) else {
        return Decision::NoOpinion;
    };
    let content = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/message/content").and_then(Value::as_str))
        .or_else(|| value.get("response").and_then(Value::as_str));
    let Some(content) = content else {
        return Decision::NoOpinion;
    };
    let Some(line) = content.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return Decision::NoOpinion;
    };
    match clean_word(line) {
        Some(word) if word.eq_ignore_ascii_case(original) => Decision::Accept,
        Some(word) => Decision::Replace(word),
        None => Decision::NoOpinion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> LlmModel {
        LlmModel::new(
            "llm",
            &LlmConfig {
                model: "test-model".into(),
                ..LlmConfig::default()
            },
        )
    }

    #[test]
    fn builds_openai_request() {
        let body = model().request_body(&Request {
            word: "helo",
            context: "say",
        });
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["model"], "test-model");
        assert_eq!(value["messages"][1]["content"], "word: helo");
        assert_eq!(value["stream"], false);
        assert!(value.get("max_tokens").is_some());
    }

    #[test]
    fn includes_context_only_when_enabled() {
        let request = Request {
            word: "helo",
            context: "say",
        };
        let value: Value = serde_json::from_str(&model().request_body(&request)).unwrap();
        assert_eq!(value["messages"][1]["content"], "word: helo");
        let model = LlmModel::new(
            "llm",
            &LlmConfig {
                send_context: true,
                ..LlmConfig::default()
            },
        );
        let value: Value = serde_json::from_str(&model.request_body(&request)).unwrap();
        assert_eq!(value["messages"][1]["content"], "word: helo\ncontext: say");
    }

    #[test]
    fn parses_chat_responses() {
        let chat = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
        assert_eq!(
            parse_response("helo", chat),
            Decision::Replace("hello".into())
        );
        let ollama = r#"{"message":{"content":"hello"}}"#;
        assert_eq!(
            parse_response("helo", ollama),
            Decision::Replace("hello".into())
        );
        let native = r#"{"response":"hello"}"#;
        assert_eq!(
            parse_response("helo", native),
            Decision::Replace("hello".into())
        );
        assert_eq!(parse_response("hello", chat), Decision::Accept);
        assert_eq!(parse_response("helo", "not json"), Decision::NoOpinion);
    }
}
