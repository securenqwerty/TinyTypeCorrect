//! Tiny leveled logger. Under systemd everything goes to the journal via stderr,
//! and optionally mirrors to a debug log file when enabled in config or GUI.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 0,
    Warn = 1,
    Info = 2,
    Debug = 3,
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);
static LOG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

pub fn set_level(name: &str) {
    let level = match name {
        "error" => Level::Error,
        "warn" => Level::Warn,
        "debug" => Level::Debug,
        _ => Level::Info,
    };
    LEVEL.store(level as u8, Ordering::Relaxed);
}

pub fn set_file(path: Option<&Path>) {
    let slot = LOG_FILE.get_or_init(|| Mutex::new(None));
    let Ok(mut guard) = slot.lock() else {
        return;
    };
    match path {
        Some(p) => {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            match OpenOptions::new().create(true).append(true).open(p) {
                Ok(file) => *guard = Some(file),
                Err(err) => {
                    *guard = None;
                    eprintln!("tinytc: warn: cannot open log file {}: {err}", p.display());
                }
            }
        }
        None => *guard = None,
    }
}

pub fn enabled(level: Level) -> bool {
    level as u8 <= LEVEL.load(Ordering::Relaxed)
}

pub fn log(level: Level, args: fmt::Arguments<'_>) {
    if !enabled(level) {
        return;
    }
    let label = match level {
        Level::Error => "error",
        Level::Warn => "warn",
        Level::Info => "info",
        Level::Debug => "debug",
    };
    eprintln!("tinytc: {label}: {args}");
    if let Some(slot) = LOG_FILE.get() {
        if let Ok(mut guard) = slot.lock() {
            if let Some(file) = guard.as_mut() {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                let _ = writeln!(
                    file,
                    "[{}.{:03}] tinytc: {label}: {args}",
                    now.as_secs(),
                    now.subsec_millis()
                );
                let _ = file.flush();
            }
        }
    }
}

#[macro_export]
macro_rules! log_error {
    ($($t:tt)*) => { $crate::log::log($crate::log::Level::Error, format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($t:tt)*) => { $crate::log::log($crate::log::Level::Warn, format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_info {
    ($($t:tt)*) => { $crate::log::log($crate::log::Level::Info, format_args!($($t)*)) };
}

#[macro_export]
macro_rules! log_debug {
    ($($t:tt)*) => { $crate::log::log($crate::log::Level::Debug, format_args!($($t)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_to_log_file_only_while_enabled() {
        let dir = std::env::temp_dir().join(format!("tinytc-log-test-{}", std::process::id()));
        let path = dir.join("debug.log");
        let _ = fs::remove_dir_all(&dir);

        set_level("debug");
        set_file(Some(&path));
        log(Level::Debug, format_args!("first entry"));
        set_file(None);
        log(Level::Debug, format_args!("second entry"));

        let text = fs::read_to_string(&path).expect("log file created");
        assert!(text.contains("tinytc: debug: first entry"));
        assert!(!text.contains("second entry"));

        let _ = fs::remove_dir_all(&dir);
        set_level("info");
    }
}
