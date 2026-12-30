//! Model that runs an external command. Hunspell output is supported directly.

use super::{clean_word, Decision, Model, Request};
use crate::config::{CommandConfig, OutputFormat};
use crate::util::{run_with_input, split_command};
use std::time::Duration;

pub struct CommandModel {
    name: String,
    config: CommandConfig,
}

impl CommandModel {
    pub fn new(name: &str, config: &CommandConfig) -> Self {
        Self {
            name: name.to_string(),
            config: config.clone(),
        }
    }
}

impl Model for CommandModel {
    fn name(&self) -> &str {
        &self.name
    }

    fn decide(&self, request: &Request<'_>) -> Decision {
        let Some((program, mut args)) = split_command(&self.config.command) else {
            crate::log_warn!("model '{}': command is empty", self.name);
            return Decision::NoOpinion;
        };
        let mut word_in_args = false;
        for arg in &mut args {
            if arg.contains("{word}") {
                word_in_args = true;
            }
            *arg = arg
                .replace("{word}", request.word)
                .replace("{context}", request.context);
        }
        let input = if word_in_args {
            String::new()
        } else {
            format!("{}\n", request.word)
        };
        let timeout = Duration::from_millis(self.config.timeout_ms.max(1));
        match run_with_input(&program, &args, input.as_bytes(), timeout) {
            Ok(out) if out.success => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                match self.config.format {
                    OutputFormat::Word => parse_word_output(request.word, &stdout),
                    OutputFormat::Hunspell => parse_hunspell_output(&stdout),
                }
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                crate::log_warn!("model '{}': command failed: {}", self.name, stderr.trim());
                Decision::NoOpinion
            }
            Err(err) => {
                crate::log_warn!("model '{}': {err:#}", self.name);
                Decision::NoOpinion
            }
        }
    }
}

/// One line: the corrected word. Empty = no opinion, same word = accepted.
fn parse_word_output(original: &str, stdout: &str) -> Decision {
    let Some(line) = stdout.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return Decision::NoOpinion;
    };
    let line = line.strip_prefix('=').unwrap_or(line).trim();
    if line == "-" || line.eq_ignore_ascii_case("ok") {
        return Decision::NoOpinion;
    }
    match clean_word(line) {
        Some(word) if word.eq_ignore_ascii_case(original) => Decision::Accept,
        Some(word) => Decision::Replace(word),
        None => Decision::NoOpinion,
    }
}

/// Parse the `hunspell -a` protocol: `*`/`+`/`-` accepted, `& ...: a, b`
/// misspelled with suggestions, `#` misspelled without any.
fn parse_hunspell_output(stdout: &str) -> Decision {
    for line in stdout.lines().rev() {
        let line = line.trim_end();
        if line.starts_with("& ") {
            if let Some((_, suggestions)) = line.split_once(':') {
                for suggestion in suggestions.split(',') {
                    if let Some(word) = clean_word(suggestion) {
                        return Decision::Replace(word);
                    }
                }
            }
            return Decision::NoOpinion;
        }
        if line.starts_with("# ") {
            return Decision::NoOpinion;
        }
        if line.starts_with('*') || line.starts_with('+') || line.starts_with('-') {
            return Decision::Accept;
        }
    }
    Decision::NoOpinion
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_word_output() {
        assert_eq!(
            parse_word_output("helo", "hello\n"),
            Decision::Replace("hello".into())
        );
        assert_eq!(parse_word_output("hello", "hello\n"), Decision::Accept);
        assert_eq!(parse_word_output("hello", "= hello\n"), Decision::Accept);
        assert_eq!(parse_word_output("hello", ""), Decision::NoOpinion);
        assert_eq!(parse_word_output("hello", "-\n"), Decision::NoOpinion);
        assert_eq!(
            parse_word_output("hello", "two words\n"),
            Decision::NoOpinion
        );
    }

    #[test]
    fn parses_hunspell_output() {
        let output = "@(#) International Ispell Version 3.2.06\n& helo 3 0: hello, help, hell\n";
        assert_eq!(
            parse_hunspell_output(output),
            Decision::Replace("hello".into())
        );
        assert_eq!(parse_hunspell_output("# qwertyzz 0\n"), Decision::NoOpinion);
        assert_eq!(parse_hunspell_output("*\n"), Decision::Accept);
        assert_eq!(parse_hunspell_output("+ root\n"), Decision::Accept);
    }

    #[test]
    fn runs_a_command_model() {
        let config = CommandConfig {
            enabled: true,
            command: "sed s/helo/hello/".into(),
            format: OutputFormat::Word,
            timeout_ms: 2000,
        };
        let model = CommandModel::new("sed", &config);
        let request = Request {
            word: "helo",
            context: "",
        };
        assert_eq!(model.decide(&request), Decision::Replace("hello".into()));

        let config = CommandConfig {
            command: "cat".into(),
            ..config
        };
        let model = CommandModel::new("cat", &config);
        assert_eq!(model.decide(&request), Decision::Accept);
    }
}
