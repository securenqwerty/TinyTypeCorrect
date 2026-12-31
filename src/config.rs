//! Configuration loading, paths and the dotted-key helpers used by the CLI.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const APP: &str = "tinytc";
/// Name of the uinput device. Input readers ignore it to avoid feedback loops.
pub const VIRTUAL_DEVICE_NAME: &str = "TinyTypeCorrect virtual keyboard";
/// The commented template is also the source of truth for the documented defaults.
pub const DEFAULT_CONFIG_TEMPLATE: &str = include_str!("../config/default.toml");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: General,
    pub keyboard: Keyboard,
    pub correction: Correction,
    pub memory: MemoryConfig,
    pub dictation: DictationConfig,
    /// Named model configurations, keyed by the name used in `correction.models`.
    pub model: BTreeMap<String, ModelConfig>,
}

impl Default for Config {
    fn default() -> Self {
        let mut model = BTreeMap::new();
        model.insert(
            "dictionary".to_string(),
            ModelConfig::Dictionary(DictionaryConfig::default()),
        );
        model.insert(
            "hunspell".to_string(),
            ModelConfig::Command(CommandConfig::hunspell()),
        );
        model.insert("llm".to_string(), ModelConfig::Llm(LlmConfig::default()));
        Self {
            general: General::default(),
            keyboard: Keyboard::default(),
            correction: Correction::default(),
            memory: MemoryConfig::default(),
            dictation: DictationConfig::default(),
            model,
        }
    }
}

impl Config {
    /// Read the effective config: explicit path, user config, system config, or defaults.
    pub fn load(explicit: Option<&Path>) -> Result<Config> {
        let Some(path) = read_config_path(explicit) else {
            return Ok(Config::default());
        };
        let text = fs::read_to_string(&path)
            .with_context(|| format!("cannot read config {}", path.display()))?;
        let parsed: Config =
            toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
        Ok(parsed.with_default_models())
    }

    /// A user config that only overrides one model should keep the other defaults.
    fn with_default_models(mut self) -> Self {
        for (name, cfg) in Config::default().model {
            self.model.entry(name).or_insert(cfg);
        }
        self
    }

    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.correction.models.is_empty() {
            out.push("correction.models is empty: nothing will ever be corrected".into());
        }
        for name in &self.correction.models {
            match self.model.get(name) {
                None => out.push(format!(
                    "correction.models references unknown model '{name}'"
                )),
                Some(m) if !m.enabled() => {
                    out.push(format!("model '{name}' is in the pipeline but disabled"))
                }
                Some(_) => {}
            }
        }
        if self.correction.min_word_len > self.correction.max_word_len {
            out.push("correction.min_word_len is greater than max_word_len".into());
        }
        if !matches!(
            self.general.log_level.as_str(),
            "error" | "warn" | "info" | "debug"
        ) {
            out.push(format!(
                "unknown log level '{}' (expected error, warn, info or debug)",
                self.general.log_level
            ));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    pub enabled: bool,
    pub log_level: String,
    /// Also mirror logs to `~/.local/share/tinytc/debug.log` (controlled by GUI/config).
    pub log_to_file: bool,
    /// How often /dev/input is rescanned for hot-plugged keyboards.
    pub device_rescan_secs: u64,
}

impl Default for General {
    fn default() -> Self {
        Self {
            enabled: true,
            log_level: "info".into(),
            log_to_file: false,
            device_rescan_secs: 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyboard {
    /// Empty = detect from the session (setxkbmap, then localectl).
    pub layouts: Vec<String>,
    pub variants: Vec<String>,
    /// None = detect; Some([]) = explicitly no options.
    pub options: Option<Vec<String>>,
    pub model: String,
    /// Empty = every keyboard-capable device in /dev/input.
    pub devices: Vec<String>,
    /// Command whose stdout is the active layout group index (0-based).
    /// None = auto-detect (KDE via D-Bus), Some("") = disabled.
    pub layout_command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Correction {
    /// Model pipeline, evaluated in order. First decisive answer wins.
    pub models: Vec<String>,
    pub min_word_len: usize,
    pub max_word_len: usize,
    pub preserve_case: bool,
    /// Delay between injected key events; some toolkits drop very fast input.
    pub typing_delay_ms: u64,
    /// Preserve the physical space while replacing the preceding word on a desktop.
    pub instant_replace: bool,
    /// Report stage durations without recording the typed word.
    pub trace_latency: bool,
    /// How many previous words are passed to models as context.
    pub context_words: usize,
    pub respect_retyping: bool,
    /// Remove accidental spaces inside a split word (e.g. `при вет` -> `привет`).
    pub merge_words: bool,
    /// Insert a missing space after internal punctuation (e.g. `привет,мир` -> `привет, мир`).
    pub fix_punctuation_spacing: bool,
    /// Fix accidental double Shift at the start of a word (e.g. `ПРивет` -> `Привет`).
    pub fix_double_caps: bool,
    /// Fix accidental Caps Lock + Shift (e.g. `пРИВЕТ` -> `Привет`).
    pub fix_inverted_caps: bool,
    /// Fix text typed on the wrong keyboard layout (e.g. `ghbdtn` -> `привет`, `руддщ` -> `hello`).
    pub fix_layout: bool,
}

impl Default for Correction {
    fn default() -> Self {
        Self {
            models: vec!["dictionary".into()],
            min_word_len: 3,
            max_word_len: 40,
            preserve_case: true,
            typing_delay_ms: 0,
            instant_replace: true,
            trace_latency: false,
            context_words: 6,
            respect_retyping: true,
            merge_words: true,
            fix_punctuation_spacing: true,
            fix_double_caps: true,
            fix_inverted_caps: true,
            fix_layout: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub enabled: bool,
    pub learn_threshold: f64,
    pub half_life_steps: f64,
    pub half_life_days: f64,
    pub max_words: usize,
    pub max_bigrams: usize,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            learn_threshold: 2.0,
            half_life_steps: 4000.0,
            half_life_days: 30.0,
            max_words: 8000,
            max_bigrams: 16000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationMode {
    Hold,
    Toggle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub enabled: bool,
    pub mode: DictationMode,
    pub hotkey: Vec<String>,
    /// `"auto"` | `"ru"` | `"en"` | `"uk"`
    pub language: String,
    pub model_pack: String,
    pub threads: usize,
    pub trailing_space: bool,
    /// Show live partial text while speaking and refine on finish.
    pub streaming: bool,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: DictationMode::Hold,
            hotkey: vec!["KEY_RIGHTALT".into()],
            language: "auto".into(),
            model_pack: "en-ru-uk".into(),
            threads: 2,
            trailing_space: true,
            streaming: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelConfig {
    Dictionary(DictionaryConfig),
    Command(CommandConfig),
    Llm(LlmConfig),
}

impl ModelConfig {
    pub fn enabled(&self) -> bool {
        match self {
            ModelConfig::Dictionary(c) => c.enabled,
            ModelConfig::Command(c) => c.enabled,
            ModelConfig::Llm(c) => c.enabled,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            ModelConfig::Dictionary(_) => "dictionary",
            ModelConfig::Command(_) => "command",
            ModelConfig::Llm(_) => "llm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DictionaryConfig {
    pub enabled: bool,
    /// Use the English/Russian frequency lists compiled into the binary.
    pub bundled: bool,
    /// Extra word-list files: plain "word [frequency]" lines or hunspell .dic files.
    pub words: Vec<String>,
    pub extra_words: Vec<String>,
    /// Maximum edit distance for a suggestion.
    pub max_distance: usize,
    pub russian_only: bool,
    pub morphology: bool,
    pub split_words: bool,
    pub phrase_decoder: bool,
    pub missing_letters: bool,
    pub use_context: bool,
    pub min_margin: f64,
    pub phrases: Vec<String>,
}

impl Default for DictionaryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bundled: true,
            words: vec![
                "/usr/share/dict/words".into(),
                "/usr/share/hunspell/en_US.dic".into(),
                "/usr/share/hunspell/ru_RU.dic".into(),
            ],
            extra_words: Vec::new(),
            max_distance: 2,
            russian_only: false,
            morphology: true,
            split_words: true,
            phrase_decoder: true,
            missing_letters: true,
            use_context: true,
            min_margin: 0.35,
            phrases: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandConfig {
    pub enabled: bool,
    /// The command line is split like a shell line (quotes are honoured) and
    /// run directly, without a shell. `{word}` and `{context}` are substituted
    /// per argument; without `{word}` the word is written to stdin.
    pub command: String,
    pub format: OutputFormat,
    pub timeout_ms: u64,
}

impl CommandConfig {
    fn hunspell() -> Self {
        Self {
            enabled: false,
            command: "hunspell -a -d en_US,ru_RU".into(),
            format: OutputFormat::Hunspell,
            timeout_ms: 800,
        }
    }
}

impl Default for CommandConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            command: String::new(),
            format: OutputFormat::Word,
            timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// stdout is the corrected word (empty = no opinion, same word = accepted).
    Word,
    /// stdout is the `hunspell -a` protocol.
    Hunspell,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub enabled: bool,
    /// Any OpenAI-compatible /chat/completions endpoint.
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the bearer token ("" = none).
    pub api_key_env: String,
    pub timeout_ms: u64,
    pub temperature: f32,
    /// Send the preceding words along with the word.
    pub send_context: bool,
    pub prompt: String,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://127.0.0.1:8080/v1/chat/completions".into(),
            model: String::new(),
            api_key_env: String::new(),
            timeout_ms: 2000,
            temperature: 0.0,
            send_context: false,
            prompt: "You are a spelling corrector. Reply with only the corrected word, or the original word if it is already correct. Never explain.".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home() -> PathBuf {
    env_path("HOME")
        .or_else(|| env_path("USERPROFILE"))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn user_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        env_path("APPDATA")
            .unwrap_or_else(|| home().join("AppData").join("Roaming"))
            .join(APP)
            .join("config.toml")
    }
    #[cfg(not(windows))]
    {
        env_path("XDG_CONFIG_HOME")
            .unwrap_or_else(|| home().join(".config"))
            .join(APP)
            .join("config.toml")
    }
}

pub fn system_config_path() -> PathBuf {
    #[cfg(windows)]
    {
        env_path("ProgramData")
            .unwrap_or_else(|| PathBuf::from("C:\\ProgramData"))
            .join(APP)
            .join("config.toml")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc").join(APP).join("config.toml")
    }
}

pub fn data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        env_path("LOCALAPPDATA")
            .unwrap_or_else(|| home().join("AppData").join("Local"))
            .join(APP)
    }
    #[cfg(not(windows))]
    {
        env_path("XDG_DATA_HOME")
            .unwrap_or_else(|| home().join(".local/share"))
            .join(APP)
    }
}

pub fn runtime_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::temp_dir().join(APP)
    }
    #[cfg(not(windows))]
    {
        if let Some(dir) = env_path("XDG_RUNTIME_DIR") {
            return dir.join(APP);
        }
        let uid = unsafe { libc::getuid() };
        let run = PathBuf::from(format!("/run/user/{uid}"));
        if run.is_dir() {
            run.join(APP)
        } else {
            PathBuf::from(format!("/tmp/{APP}-{uid}"))
        }
    }
}

pub fn user_words_path() -> PathBuf {
    data_dir().join("words.txt")
}

pub fn user_memory_path() -> PathBuf {
    data_dir().join("memory.json")
}

pub fn asr_dir() -> PathBuf {
    data_dir().join("asr")
}

pub fn debug_log_path() -> PathBuf {
    data_dir().join("debug.log")
}

pub fn pid_path() -> PathBuf {
    runtime_dir().join("tinytc.pid")
}

pub fn pause_path() -> PathBuf {
    runtime_dir().join("paused")
}

/// Path used when reading the config (may be the system config).
pub fn read_config_path(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return Some(p.to_path_buf());
    }
    let user = user_config_path();
    if user.exists() {
        return Some(user);
    }
    let system = system_config_path();
    system.exists().then_some(system)
}

/// Path used when writing config from the CLI.
pub fn write_config_path(explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(user_config_path)
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(path)
    }
}

/// Write `config` atomically to the effective user config path (or `explicit`).
pub fn save_config(config: &Config, explicit: Option<&Path>) -> Result<PathBuf> {
    let target = write_config_path(explicit);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let text = toml::to_string_pretty(config).context("cannot serialize config")?;
    let tmp = target.with_extension("toml.tmp");
    fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("cannot rename to {}", target.display()))?;
    Ok(target)
}

/// Return the PID of a running `tinytc` daemon, if any.
pub fn daemon_pid() -> Option<u32> {
    let pid = fs::read_to_string(pid_path())
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok())?;
    crate::util::pid_alive(pid).then_some(pid)
}

/// Ask a running `tinytc` daemon to reload its config via `SIGHUP`.
pub fn notify_daemon() -> bool {
    #[cfg(unix)]
    {
        let Some(pid) = daemon_pid() else {
            return false;
        };
        // SAFETY: sending SIGHUP to a verified live PID owned by the user.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGHUP) == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Read words from the user dictionary (`words.txt`).
pub fn load_user_words() -> Vec<String> {
    let Ok(text) = fs::read_to_string(user_words_path()) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// Persist words atomically to the user dictionary (`words.txt`).
pub fn save_user_words(words: &[String]) -> Result<()> {
    let path = user_words_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let mut text = words.join("\n");
    if !words.is_empty() {
        text.push('\n');
    }
    let tmp = path.with_extension("txt.tmp");
    fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("cannot rename to {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Dotted-key TOML editing
// ---------------------------------------------------------------------------

pub fn get_value<'a>(root: &'a toml::Value, key: &str) -> Option<&'a toml::Value> {
    let mut cur = root;
    for part in key.split('.') {
        cur = cur.as_table()?.get(part)?;
    }
    Some(cur)
}

pub fn set_value(root: &mut toml::Value, key: &str, value: toml::Value) -> Result<()> {
    let parts: Vec<&str> = key.split('.').collect();
    anyhow::ensure!(!parts.iter().any(|p| p.is_empty()), "invalid key '{key}'");
    let (last, parents) = parts.split_last().expect("split_last on non-empty");
    let mut cur = root;
    for part in parents {
        let table = cur
            .as_table_mut()
            .ok_or_else(|| anyhow::anyhow!("'{}' is not a table", part))?;
        cur = table
            .entry(part.to_string())
            .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    }
    let table = cur
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("cannot set '{key}': parent is not a table"))?;
    table.insert(last.to_string(), value);
    Ok(())
}

pub fn unset_value(root: &mut toml::Value, key: &str) -> bool {
    let parts: Vec<&str> = key.split('.').collect();
    let (last, parents) = match parts.split_last() {
        Some(v) => v,
        None => return false,
    };
    let mut cur = root;
    for part in parents {
        match cur.as_table_mut().and_then(|t| t.get_mut(*part)) {
            Some(next) => cur = next,
            None => return false,
        }
    }
    cur.as_table_mut()
        .map(|t| t.remove(*last).is_some())
        .unwrap_or(false)
}

/// CLI values are TOML literals when they parse as one, plain strings otherwise.
pub fn parse_value(raw: &str) -> toml::Value {
    let wrapped = format!("v = {raw}");
    match toml::from_str::<toml::Value>(&wrapped) {
        Ok(mut v) => v
            .as_table_mut()
            .and_then(|t| t.remove("v"))
            .unwrap_or(toml::Value::String(raw.into())),
        Err(_) => toml::Value::String(raw.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_matches_code_defaults() {
        let from_template: Config =
            toml::from_str(DEFAULT_CONFIG_TEMPLATE).expect("template parses");
        assert_eq!(from_template, Config::default());
    }

    #[test]
    fn dotted_get_set_unset() {
        let mut v = toml::Value::Table(toml::Table::new());
        set_value(&mut v, "correction.models", parse_value(r#"["llm"]"#)).unwrap();
        assert_eq!(
            get_value(&v, "correction.models")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        set_value(&mut v, "general.log_level", parse_value("debug")).unwrap();
        assert_eq!(
            get_value(&v, "general.log_level").unwrap().as_str(),
            Some("debug")
        );
        assert!(unset_value(&mut v, "general.log_level"));
        assert!(get_value(&v, "general.log_level").is_none());
        assert!(!unset_value(&mut v, "general.log_level"));
    }

    #[test]
    fn cli_value_parsing() {
        assert_eq!(parse_value("true"), toml::Value::Boolean(true));
        assert_eq!(parse_value("42"), toml::Value::Integer(42));
        assert_eq!(parse_value("hello"), toml::Value::String("hello".into()));
        assert_eq!(
            parse_value(r#""hello world""#),
            toml::Value::String("hello world".into())
        );
    }
}
