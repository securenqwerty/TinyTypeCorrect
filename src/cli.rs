//! Command line interface: the daemon plus everything needed to configure it.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::{self, Config};
use crate::engine;
use crate::models;
use crate::util::pid_alive;

#[derive(Parser)]
#[command(
    name = "tinytc",
    version,
    about = "TinyTypeCorrect: typing autocorrect for Linux (X11, Wayland, TTY)",
    long_about = None
)]
struct Cli {
    /// Config file to use instead of the XDG/system location
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the autocorrect daemon (normally via the systemd user service)
    Run {
        /// Print corrections instead of injecting them
        #[arg(long)]
        dry_run: bool,
    },
    /// Check or correct a single word
    Check {
        word: String,
        #[arg(long, default_value = "")]
        context: String,
        #[arg(long)]
        json: bool,
    },
    /// Show or change configuration
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// List, enable, select or test models
    Models {
        #[command(subcommand)]
        action: ModelsAction,
    },
    /// Manage the user dictionary
    Words {
        #[command(subcommand)]
        action: WordsAction,
    },
    /// Inspect or reset adaptive user memory
    Memory {
        #[command(subcommand)]
        action: MemoryAction,
    },
    /// Offline voice dictation status and model downloads
    Dictation {
        #[command(subcommand)]
        action: DictationAction,
    },
    /// List keyboard devices visible to tinytc
    Devices,
    /// Show daemon and configuration status
    Status,
    /// Pause corrections
    Pause,
    /// Resume corrections
    Resume,
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Print the config file currently in use
    Path,
    /// Print the effective configuration
    Show,
    /// Write the default config to the user config path
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Print one value (dotted key, e.g. correction.models)
    Get { key: String },
    /// Set one value (dotted key)
    Set { key: String, value: String },
    /// Remove one value
    Unset { key: String },
    /// Open the user config in $EDITOR
    Edit,
}

#[derive(Subcommand)]
enum ModelsAction {
    /// List configured models and the active pipeline
    List,
    /// Make one model the whole pipeline
    Use {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    /// Ask one model about one word
    Test {
        name: String,
        word: String,
        #[arg(long, default_value = "")]
        context: String,
    },
}

#[derive(Subcommand)]
enum WordsAction {
    Add { word: String },
    Remove { word: String },
    List,
}

#[derive(Subcommand)]
enum MemoryAction {
    /// Show adaptive memory statistics
    Stats,
    /// Forget one word from adaptive memory
    Forget { word: String },
    /// Clear all adaptive memory
    Reset,
}

#[derive(Subcommand)]
enum DictationAction {
    /// Show dictation configuration and model file status
    Status,
    /// Download TinyASR, Silero VAD and tinylid models
    Download,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Run { dry_run } => crate::daemon::run(cli.config, dry_run),
        Command::Check {
            word,
            context,
            json,
        } => check(cli.config.as_deref(), &word, &context, json),
        Command::Config { action } => config_cmd(cli.config.as_deref(), action),
        Command::Models { action } => models_cmd(cli.config.as_deref(), action),
        Command::Words { action } => words_cmd(action),
        Command::Memory { action } => memory_cmd(cli.config.as_deref(), action),
        Command::Dictation { action } => dictation_cmd(cli.config.as_deref(), action),
        Command::Devices => devices(),
        Command::Status => status(cli.config.as_deref()),
        Command::Pause => set_paused(true),
        Command::Resume => set_paused(false),
    }
}

/// Read-only commands treat a missing explicit config file as "use defaults".
fn load_for_cli(config_path: Option<&Path>) -> Result<Config> {
    if let Some(path) = config_path {
        if !path.exists() {
            return Ok(Config::default());
        }
    }
    Config::load(config_path)
}

fn check(config_path: Option<&Path>, word: &str, context: &str, json: bool) -> Result<()> {
    let config = load_for_cli(config_path)?;
    crate::log::set_level(&config.general.log_level);
    let mem = if config.memory.enabled {
        Some(std::sync::Arc::new(std::sync::RwLock::new(
            crate::memory::UserMemory::load(&config::user_memory_path(), config.memory.clone()),
        )))
    } else {
        None
    };
    let models = models::build_pipeline_with_memory(&config, mem);
    let merged = if config.correction.merge_words {
        context
            .split_whitespace()
            .next_back()
            .and_then(|prev| engine::try_merge(&models, &config.correction, prev, word, context))
    } else {
        None
    };
    let result = merged.or_else(|| engine::correct(&models, &config.correction, word, context));
    if json {
        let value = match &result {
            Some(c) => serde_json::json!({
                "word": word,
                "corrected": c.corrected,
                "model": c.model,
            }),
            None => serde_json::json!({ "word": word, "corrected": null, "model": null }),
        };
        println!("{value}");
    } else {
        match result {
            Some(c) => println!("{} -> {} ({})", c.original, c.corrected, c.model),
            None => println!("{word} (no change suggested)"),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// config
// ---------------------------------------------------------------------------

fn config_cmd(config_path: Option<&Path>, action: ConfigAction) -> Result<()> {
    match action {
        ConfigAction::Path => match config::read_config_path(config_path) {
            Some(path) => println!("{}", path.display()),
            None => println!("built-in defaults (no config file)"),
        },
        ConfigAction::Show => {
            let config = load_for_cli(config_path)?;
            print!("{}", toml::to_string_pretty(&config)?);
        }
        ConfigAction::Init { force } => {
            let target = config::write_config_path(config_path);
            if target.exists() && !force {
                bail!(
                    "{} already exists (use --force to overwrite)",
                    target.display()
                );
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&target, config::DEFAULT_CONFIG_TEMPLATE)
                .with_context(|| format!("cannot write {}", target.display()))?;
            println!("wrote {}", target.display());
        }
        ConfigAction::Get { key } => {
            let value = toml::Value::try_from(load_for_cli(config_path)?)?;
            match config::get_value(&value, &key) {
                Some(toml::Value::String(s)) => println!("{s}"),
                Some(v) => println!("{v}"),
                None => bail!("key '{key}' is not set"),
            }
        }
        ConfigAction::Set { key, value } => {
            let (target, mut root) = editable_toml(config_path)?;
            config::set_value(&mut root, &key, config::parse_value(&value))?;
            save_toml(&target, &root)?;
            println!("{key} = {value}  ({})", target.display());
            notify_daemon();
        }
        ConfigAction::Unset { key } => {
            let (target, mut root) = editable_toml(config_path)?;
            if !config::unset_value(&mut root, &key) {
                bail!("key '{key}' is not set");
            }
            save_toml(&target, &root)?;
            println!("unset {key}  ({})", target.display());
            notify_daemon();
        }
        ConfigAction::Edit => {
            let (target, _) = editable_toml(config_path)?;
            if !target.exists() {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&target, config::DEFAULT_CONFIG_TEMPLATE)?;
            }
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "vi".into());
            let status = std::process::Command::new(&editor).arg(&target).status()?;
            if !status.success() {
                bail!("{editor} exited with {status}");
            }
            let text = fs::read_to_string(&target)?;
            if let Err(err) = toml::from_str::<Config>(&text) {
                eprintln!("warning: {} is not valid: {err}", target.display());
            } else {
                notify_daemon();
            }
        }
    }
    Ok(())
}

fn effective_toml(config_path: Option<&Path>) -> Result<toml::Value> {
    if let Some(path) = config_path {
        if !path.exists() {
            return toml::from_str(config::DEFAULT_CONFIG_TEMPLATE).context("invalid template");
        }
    }
    match config::read_config_path(config_path) {
        Some(path) => {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))
        }
        None => toml::from_str(config::DEFAULT_CONFIG_TEMPLATE).context("invalid template"),
    }
}

/// Read the file to edit (user config, else system config, else defaults).
fn editable_toml(config_path: Option<&Path>) -> Result<(PathBuf, toml::Value)> {
    let target = config::write_config_path(config_path);
    let value = if target.exists() {
        let text = fs::read_to_string(&target)?;
        toml::from_str(&text).with_context(|| format!("invalid {}", target.display()))?
    } else {
        effective_toml(config_path)?
    };
    Ok((target, value))
}

fn save_toml(target: &Path, root: &toml::Value) -> Result<()> {
    // Validate before writing so a typo cannot break the daemon's config.
    let ordered = order_tables(root.clone());
    let text = toml::to_string_pretty(&ordered)?;
    toml::from_str::<Config>(&text).context("refusing to write an invalid configuration")?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(target, text).with_context(|| format!("cannot write {}", target.display()))
}

/// TOML requires plain values before sub-tables inside one table.
fn order_tables(value: toml::Value) -> toml::Value {
    match value {
        toml::Value::Table(table) => {
            let mut plain = toml::Table::new();
            let mut tables = toml::Table::new();
            for (key, value) in table {
                match value {
                    toml::Value::Table(_) => {
                        tables.insert(key, order_tables(value));
                    }
                    other => {
                        plain.insert(key, other);
                    }
                }
            }
            for (key, value) in tables {
                plain.insert(key, value);
            }
            toml::Value::Table(plain)
        }
        other => other,
    }
}

fn notify_daemon() {
    let Ok(text) = fs::read_to_string(config::pid_path()) else {
        return;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return;
    };
    if !pid_alive(pid) {
        return;
    }
    // SAFETY: kill with a valid pid and signal number.
    if unsafe { libc::kill(pid as i32, libc::SIGHUP) } == 0 {
        println!("tinytc daemon reloaded");
    }
}

// ---------------------------------------------------------------------------
// models
// ---------------------------------------------------------------------------

fn models_cmd(config_path: Option<&Path>, action: ModelsAction) -> Result<()> {
    match action {
        ModelsAction::List => {
            let config = load_for_cli(config_path)?;
            println!("pipeline: {}", config.correction.models.join(" -> "));
            for (name, model) in &config.model {
                let active = config.correction.models.iter().any(|n| n == name);
                println!(
                    "{name:<16} {:<10} {:<8} {}",
                    model.kind(),
                    if model.enabled() {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if active { "in pipeline" } else { "" }
                );
            }
        }
        ModelsAction::Use { name } => {
            require_model(config_path, &name)?;
            let enable_key = format!("model.{name}.enabled");
            set_config_values(
                config_path,
                &[
                    (
                        "correction.models",
                        toml::Value::Array(vec![toml::Value::String(name.clone())]),
                    ),
                    (&enable_key, toml::Value::Boolean(true)),
                ],
            )?;
            println!("pipeline: {name}");
        }
        ModelsAction::Enable { name } => {
            require_model(config_path, &name)?;
            set_config_values(
                config_path,
                &[(&format!("model.{name}.enabled"), toml::Value::Boolean(true))],
            )?;
        }
        ModelsAction::Disable { name } => {
            require_model(config_path, &name)?;
            set_config_values(
                config_path,
                &[(
                    &format!("model.{name}.enabled"),
                    toml::Value::Boolean(false),
                )],
            )?;
        }
        ModelsAction::Test {
            name,
            word,
            context,
        } => {
            let config = load_for_cli(config_path)?;
            let model_config = config
                .model
                .get(&name)
                .with_context(|| format!("unknown model '{name}'"))?;
            let model = models::build_one(&name, model_config);
            let request = models::Request {
                word: &word,
                context: &context,
            };
            println!("{}: {:?}", model.name(), model.decide(&request));
        }
    }
    Ok(())
}

fn require_model(config_path: Option<&Path>, name: &str) -> Result<()> {
    let config = load_for_cli(config_path)?;
    if !config.model.contains_key(name) {
        bail!("unknown model '{name}' (configure it under [model.{name}])");
    }
    Ok(())
}

fn set_config_values(config_path: Option<&Path>, values: &[(&str, toml::Value)]) -> Result<()> {
    let (target, mut root) = editable_toml(config_path)?;
    for (key, value) in values {
        config::set_value(&mut root, key, value.clone())?;
    }
    save_toml(&target, &root)?;
    notify_daemon();
    Ok(())
}

// ---------------------------------------------------------------------------
// words
// ---------------------------------------------------------------------------

fn words_cmd(action: WordsAction) -> Result<()> {
    let path = config::user_words_path();
    let mut words: Vec<String> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    match action {
        WordsAction::List => {
            words.sort();
            words.dedup();
            for word in words {
                println!("{word}");
            }
        }
        WordsAction::Add { word } => {
            let word = word.trim();
            if word.is_empty() {
                bail!("empty word");
            }
            if words.iter().any(|w| w.eq_ignore_ascii_case(word)) {
                println!("{word} is already in the dictionary");
            } else {
                words.push(word.to_string());
                save_words(&path, &words)?;
                println!("added {word} ({})", path.display());
                notify_daemon();
            }
        }
        WordsAction::Remove { word } => {
            let before = words.len();
            words.retain(|w| !w.eq_ignore_ascii_case(word.trim()));
            if words.len() == before {
                bail!("{word} is not in the dictionary");
            }
            save_words(&path, &words)?;
            println!("removed {word} ({})", path.display());
            notify_daemon();
        }
    }
    Ok(())
}

fn save_words(path: &Path, words: &[String]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut text = words.join("\n");
    text.push('\n');
    fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

// ---------------------------------------------------------------------------
// memory
// ---------------------------------------------------------------------------

fn memory_cmd(config_path: Option<&Path>, action: MemoryAction) -> Result<()> {
    let config = load_for_cli(config_path)?;
    let path = config::user_memory_path();
    let mut mem = crate::memory::UserMemory::load(&path, config.memory.clone());
    match action {
        MemoryAction::Stats => {
            let s = mem.stats();
            println!("path:       {}", path.display());
            println!("enabled:    {}", config.memory.enabled);
            println!("step:       {}", s.step);
            println!("words:      {}", s.words);
            println!("bigrams:    {}", s.bigrams);
            println!("rejections: {} ({} protected)", s.rejections, s.protected_words);
            println!("pairs:      {}", s.pair_rejections);
        }
        MemoryAction::Forget { word } => {
            if mem.forget(&word) {
                mem.save_atomic(&path)?;
                println!("forgot '{word}'");
            } else {
                println!("'{word}' not found in memory");
            }
        }
        MemoryAction::Reset => {
            mem.reset();
            mem.save_atomic(&path)?;
            println!("adaptive memory reset");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// dictation
// ---------------------------------------------------------------------------

fn dictation_cmd(config_path: Option<&Path>, action: DictationAction) -> Result<()> {
    let config = load_for_cli(config_path)?;
    let dcfg = &config.dictation;
    match action {
        DictationAction::Status => {
            let paths = crate::dictation::model_paths(dcfg);
            let fmt_file = |p: &Path| match fs::metadata(p) {
                Ok(m) if m.len() > 0 => format!("ready ({:.1} MiB)", m.len() as f64 / 1_048_576.0),
                _ => "missing".to_string(),
            };
            println!("enabled:    {}", dcfg.enabled);
            println!(
                "mode:       {}",
                match dcfg.mode {
                    config::DictationMode::Hold => "hold",
                    config::DictationMode::Toggle => "toggle",
                }
            );
            println!("hotkey:     {}", dcfg.hotkey.join(" + "));
            println!("language:   {}", dcfg.language);
            println!("model_pack: {}", dcfg.model_pack);
            println!("threads:    {}", dcfg.threads);
            println!("dir:        {}", config::asr_dir().display());
            println!("asr:        {} ({})", fmt_file(&paths.asr), paths.asr.display());
            println!("vad:        {} ({})", fmt_file(&paths.vad), paths.vad.display());
            println!("lid:        {} ({})", fmt_file(&paths.lid), paths.lid.display());
            println!(
                "compiled:   {}",
                if cfg!(feature = "dictation") {
                    "yes"
                } else {
                    "no (rebuild with --features dictation)"
                }
            );
        }
        DictationAction::Download => {
            println!(
                "Downloading TinyASR ({}) to {} ...",
                dcfg.model_pack,
                config::asr_dir().display()
            );
            crate::dictation::download_models(dcfg)?;
            println!("Models downloaded successfully.");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// misc
// ---------------------------------------------------------------------------

fn devices() -> Result<()> {
    let keyboards = crate::input::list_keyboards();
    if keyboards.is_empty() {
        println!("no keyboard devices found; is the user in the 'input' group? (see README)");
        return Ok(());
    }
    for (path, name) in keyboards {
        println!("{:<24} {name}", path.display());
    }
    Ok(())
}

fn status(config_path: Option<&Path>) -> Result<()> {
    let config = load_for_cli(config_path)?;
    println!("tinytc {}", env!("CARGO_PKG_VERSION"));
    match config::read_config_path(config_path) {
        Some(path) => println!("config:  {}", path.display()),
        None => println!("config:  built-in defaults"),
    }
    println!("data:    {}", config::data_dir().display());
    println!("runtime: {}", config::runtime_dir().display());

    let pid = fs::read_to_string(config::pid_path())
        .ok()
        .and_then(|t| t.trim().parse::<u32>().ok());
    match pid {
        Some(pid) if pid_alive(pid) => println!("daemon:  running (pid {pid})"),
        _ => println!("daemon:  not running"),
    }
    println!(
        "paused:  {}",
        if config::pause_path().exists() {
            "yes"
        } else {
            "no"
        }
    );
    println!("pipeline: {}", config.correction.models.join(" -> "));
    let models = config
        .model
        .iter()
        .map(|(name, m)| {
            format!(
                "{name} ({}, {})",
                m.kind(),
                if m.enabled() { "enabled" } else { "disabled" }
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    println!("models:  {models}");
    println!("keyboards: {}", crate::input::list_keyboards().len());
    for warning in config.warnings() {
        println!("warning: {warning}");
    }
    Ok(())
}

fn set_paused(paused: bool) -> Result<()> {
    let dir = config::runtime_dir();
    fs::create_dir_all(&dir)?;
    let path = config::pause_path();
    if paused {
        fs::write(&path, "")?;
        println!("corrections paused (resume with: tinytc resume)");
    } else if path.exists() {
        fs::remove_file(&path)?;
        println!("corrections resumed");
    } else {
        println!("corrections are not paused");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn reorders_tables_before_serializing() {
        let mut root = toml::Value::Table(toml::Table::new());
        config::set_value(
            &mut root,
            "model.test.type",
            toml::Value::String("command".into()),
        )
        .unwrap();
        config::set_value(&mut root, "general.enabled", toml::Value::Boolean(true)).unwrap();
        let text = toml::to_string_pretty(&order_tables(root)).unwrap();
        assert!(text.find("general").unwrap() < text.find("model").unwrap());
    }
}
