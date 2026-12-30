pub mod cli;
pub mod config;
#[cfg(target_os = "linux")]
pub mod daemon;
#[cfg(windows)]
#[path = "win_daemon.rs"]
pub mod daemon;
pub mod dictation;
pub mod engine;
#[cfg(target_os = "linux")]
pub mod input;
#[cfg(not(target_os = "linux"))]
pub mod input {
    use std::path::PathBuf;
    pub fn list_keyboards() -> Vec<(PathBuf, String)> {
        Vec::new()
    }
}
#[cfg(target_os = "linux")]
pub mod layout;
#[cfg(not(target_os = "linux"))]
pub mod layout {
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Stroke {
        pub keycode: u32,
        pub level: u32,
    }
    pub struct Layout;
    impl Layout {
        pub fn word_for_group(&self, _strokes: &[Stroke], _group: u32) -> Option<String> {
            None
        }
    }
}
pub mod log;
pub mod memory;
pub mod models;
#[cfg(test)]
mod scenarios;
pub mod update;
pub mod util;
