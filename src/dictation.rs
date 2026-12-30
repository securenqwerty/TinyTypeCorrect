//! Offline voice dictation powered by `dkaraush/tinyasr` (INT4 Zipformer +
//! Silero VAD + `tinylid` language identification).

use anyhow::{bail, Context, Result};
#[cfg(target_os = "linux")]
use evdev::KeyCode;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(target_os = "linux")]
use crate::config::DictationMode;
use crate::config::{self, DictationConfig};

const SAMPLE_RATE: usize = 16_000;
/// Cap recorded audio at 5 minutes (~19 MiB of f32 PCM).
const MAX_SAMPLES: usize = SAMPLE_RATE * 300;
/// Ignore accidental taps shorter than 0.2 seconds.
#[cfg_attr(not(feature = "dictation"), allow(dead_code))]
const MIN_SAMPLES: usize = SAMPLE_RATE / 5;

const HF_BASE_URL: &str = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models";

// ---------------------------------------------------------------------------
// Hotkey parsing & state machine (Linux evdev)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub fn parse_keycode(name: &str) -> Option<KeyCode> {
    let raw = name.trim();
    if raw.is_empty() {
        return None;
    }
    let upper = raw.to_ascii_uppercase();
    match upper.as_str() {
        "KEY_RIGHTALT" | "RIGHTALT" | "ALTGR" | "RALT" => Some(KeyCode::KEY_RIGHTALT),
        "KEY_LEFTALT" | "LEFTALT" | "ALT" | "LALT" => Some(KeyCode::KEY_LEFTALT),
        "KEY_LEFTCTRL" | "LEFTCTRL" | "CTRL" | "LCTRL" => Some(KeyCode::KEY_LEFTCTRL),
        "KEY_RIGHTCTRL" | "RIGHTCTRL" | "RCTRL" => Some(KeyCode::KEY_RIGHTCTRL),
        "KEY_LEFTSHIFT" | "LEFTSHIFT" | "SHIFT" | "LSHIFT" => Some(KeyCode::KEY_LEFTSHIFT),
        "KEY_RIGHTSHIFT" | "RIGHTSHIFT" | "RSHIFT" => Some(KeyCode::KEY_RIGHTSHIFT),
        "KEY_LEFTMETA" | "LEFTMETA" | "SUPER" | "META" | "LMETA" => Some(KeyCode::KEY_LEFTMETA),
        "KEY_RIGHTMETA" | "RIGHTMETA" | "RMETA" => Some(KeyCode::KEY_RIGHTMETA),
        "KEY_SPACE" | "SPACE" => Some(KeyCode::KEY_SPACE),
        "KEY_CAPSLOCK" | "CAPSLOCK" | "CAPS" => Some(KeyCode::KEY_CAPSLOCK),
        "KEY_SCROLLLOCK" | "SCROLLLOCK" => Some(KeyCode::KEY_SCROLLLOCK),
        "KEY_PAUSE" | "PAUSE" => Some(KeyCode::KEY_PAUSE),
        "KEY_INSERT" | "INSERT" | "INS" => Some(KeyCode::KEY_INSERT),
        "KEY_HOME" | "HOME" => Some(KeyCode::KEY_HOME),
        "KEY_END" | "END" => Some(KeyCode::KEY_END),
        "KEY_PAGEUP" | "PAGEUP" | "PGUP" => Some(KeyCode::KEY_PAGEUP),
        "KEY_PAGEDOWN" | "PAGEDOWN" | "PGDN" => Some(KeyCode::KEY_PAGEDOWN),
        "KEY_GRAVE" | "GRAVE" | "TILDE" => Some(KeyCode::KEY_GRAVE),
        "KEY_TAB" | "TAB" => Some(KeyCode::KEY_TAB),
        "KEY_F1" | "F1" => Some(KeyCode::KEY_F1),
        "KEY_F2" | "F2" => Some(KeyCode::KEY_F2),
        "KEY_F3" | "F3" => Some(KeyCode::KEY_F3),
        "KEY_F4" | "F4" => Some(KeyCode::KEY_F4),
        "KEY_F5" | "F5" => Some(KeyCode::KEY_F5),
        "KEY_F6" | "F6" => Some(KeyCode::KEY_F6),
        "KEY_F7" | "F7" => Some(KeyCode::KEY_F7),
        "KEY_F8" | "F8" => Some(KeyCode::KEY_F8),
        "KEY_F9" | "F9" => Some(KeyCode::KEY_F9),
        "KEY_F10" | "F10" => Some(KeyCode::KEY_F10),
        "KEY_F11" | "F11" => Some(KeyCode::KEY_F11),
        "KEY_F12" | "F12" => Some(KeyCode::KEY_F12),
        "KEY_F13" | "F13" => Some(KeyCode::KEY_F13),
        "KEY_F14" | "F14" => Some(KeyCode::KEY_F14),
        "KEY_F15" | "F15" => Some(KeyCode::KEY_F15),
        "KEY_F16" | "F16" => Some(KeyCode::KEY_F16),
        "KEY_F17" | "F17" => Some(KeyCode::KEY_F17),
        "KEY_F18" | "F18" => Some(KeyCode::KEY_F18),
        "KEY_F19" | "F19" => Some(KeyCode::KEY_F19),
        "KEY_F20" | "F20" => Some(KeyCode::KEY_F20),
        "KEY_A" | "A" => Some(KeyCode::KEY_A),
        "KEY_B" | "B" => Some(KeyCode::KEY_B),
        "KEY_C" | "C" => Some(KeyCode::KEY_C),
        "KEY_D" | "D" => Some(KeyCode::KEY_D),
        "KEY_E" | "E" => Some(KeyCode::KEY_E),
        "KEY_F" | "F" => Some(KeyCode::KEY_F),
        "KEY_G" | "G" => Some(KeyCode::KEY_G),
        "KEY_H" | "H" => Some(KeyCode::KEY_H),
        "KEY_I" | "I" => Some(KeyCode::KEY_I),
        "KEY_J" | "J" => Some(KeyCode::KEY_J),
        "KEY_K" | "K" => Some(KeyCode::KEY_K),
        "KEY_L" | "L" => Some(KeyCode::KEY_L),
        "KEY_M" | "M" => Some(KeyCode::KEY_M),
        "KEY_N" | "N" => Some(KeyCode::KEY_N),
        "KEY_O" | "O" => Some(KeyCode::KEY_O),
        "KEY_P" | "P" => Some(KeyCode::KEY_P),
        "KEY_Q" | "Q" => Some(KeyCode::KEY_Q),
        "KEY_R" | "R" => Some(KeyCode::KEY_R),
        "KEY_S" | "S" => Some(KeyCode::KEY_S),
        "KEY_T" | "T" => Some(KeyCode::KEY_T),
        "KEY_U" | "U" => Some(KeyCode::KEY_U),
        "KEY_V" | "V" => Some(KeyCode::KEY_V),
        "KEY_W" | "W" => Some(KeyCode::KEY_W),
        "KEY_X" | "X" => Some(KeyCode::KEY_X),
        "KEY_Y" | "Y" => Some(KeyCode::KEY_Y),
        "KEY_Z" | "Z" => Some(KeyCode::KEY_Z),
        "KEY_MICMUTE" | "MICMUTE" => Some(KeyCode::KEY_MICMUTE),
        "KEY_COMPOSE" | "COMPOSE" | "MENU" => Some(KeyCode::KEY_COMPOSE),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
pub fn format_keycode(code: KeyCode) -> String {
    format!("{code:?}")
}

#[cfg(target_os = "linux")]
pub fn parse_hotkey(keys: &[String]) -> Vec<KeyCode> {
    let mut out = Vec::with_capacity(keys.len());
    for name in keys {
        let Some(code) = parse_keycode(name) else {
            return Vec::new();
        };
        if !out.contains(&code) {
            out.push(code);
        }
    }
    out
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationAction {
    Start,
    Stop,
    Cancel,
}

#[cfg(target_os = "linux")]
pub struct HotkeyMatcher {
    combo: Vec<KeyCode>,
    mode: DictationMode,
    combo_was_down: bool,
    recording: bool,
}

#[cfg(target_os = "linux")]
impl HotkeyMatcher {
    pub fn new(cfg: &DictationConfig) -> Self {
        Self {
            combo: parse_hotkey(&cfg.hotkey),
            mode: cfg.mode,
            combo_was_down: false,
            recording: false,
        }
    }

    pub fn update_config(&mut self, cfg: &DictationConfig) {
        self.combo = parse_hotkey(&cfg.hotkey);
        self.mode = cfg.mode;
        self.combo_was_down = false;
        self.recording = false;
    }

    pub fn is_recording(&self) -> bool {
        self.recording
    }

    pub fn is_combo_down(&self) -> bool {
        self.combo_was_down
    }

    pub fn on_key_change(
        &mut self,
        pressed: &HashSet<KeyCode>,
        is_esc_press: bool,
    ) -> Option<DictationAction> {
        if self.recording && is_esc_press {
            self.recording = false;
            return Some(DictationAction::Cancel);
        }
        let combo_down = !self.combo.is_empty() && self.combo.iter().all(|k| pressed.contains(k));
        let was_down = self.combo_was_down;
        self.combo_was_down = combo_down;

        match self.mode {
            DictationMode::Hold => {
                if !was_down && combo_down && !self.recording {
                    self.recording = true;
                    Some(DictationAction::Start)
                } else if was_down && !combo_down && self.recording {
                    self.recording = false;
                    Some(DictationAction::Stop)
                } else {
                    None
                }
            }
            DictationMode::Toggle => {
                if !was_down && combo_down {
                    self.recording = !self.recording;
                    if self.recording {
                        Some(DictationAction::Start)
                    } else {
                        Some(DictationAction::Stop)
                    }
                } else {
                    None
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Model paths & download
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub asr: PathBuf,
    pub vad: PathBuf,
    pub lid: PathBuf,
}

pub fn model_paths(cfg: &DictationConfig) -> ModelPaths {
    let dir = config::asr_dir();
    ModelPaths {
        asr: dir.join(format!("{}.tzf", cfg.model_pack)),
        vad: dir.join("silero_vad.onnx"),
        lid: dir.join("tinylid.bin"),
    }
}

pub fn models_ready(cfg: &DictationConfig) -> bool {
    let paths = model_paths(cfg);
    file_nonempty(&paths.asr) && file_nonempty(&paths.vad)
}

fn file_nonempty(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.len() > 0).unwrap_or(false)
}

pub fn download_models(cfg: &DictationConfig) -> Result<()> {
    let dir = config::asr_dir();
    fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let paths = model_paths(cfg);
    let targets = [
        (format!("{}.tzf.gz", cfg.model_pack), paths.asr),
        ("silero_vad.onnx.gz".to_string(), paths.vad),
        ("tinylid.bin.gz".to_string(), paths.lid),
    ];
    for (remote_name, dest) in targets {
        if file_nonempty(&dest) {
            continue;
        }
        download_and_gunzip(&format!("{HF_BASE_URL}/{remote_name}"), &dest)?;
    }
    Ok(())
}

fn download_and_gunzip(url: &str, dest: &Path) -> Result<()> {
    let gz_tmp = dest.with_extension("gz.tmp");
    let out_tmp = dest.with_extension("tmp");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(&gz_tmp)
        .arg(url)
        .status()
        .context("failed to spawn curl")?;
    if !status.success() {
        let _ = fs::remove_file(&gz_tmp);
        bail!("curl failed downloading {url} (status {status})");
    }
    let out_file = fs::File::create(&out_tmp)
        .with_context(|| format!("cannot create {}", out_tmp.display()))?;
    let unzip_status = Command::new("gzip")
        .arg("-dc")
        .arg(&gz_tmp)
        .stdout(Stdio::from(out_file))
        .status()
        .context("failed to spawn gzip")?;
    let _ = fs::remove_file(&gz_tmp);
    if !unzip_status.success() {
        let _ = fs::remove_file(&out_tmp);
        bail!("gzip failed unpacking {url} (status {unzip_status})");
    }
    fs::rename(&out_tmp, dest)
        .with_context(|| format!("cannot move unpacked file to {}", dest.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Audio capture (pw-record with arecord fallback)
// ---------------------------------------------------------------------------

pub struct AudioRecorder {
    child: Child,
    samples: Arc<Mutex<Vec<f32>>>,
    reader: Option<thread::JoinHandle<()>>,
}

/// Compute the minimal `(backspaces, suffix)` diff to transform `displayed` into `target`.
pub fn diff_text(displayed: &str, target: &str) -> (usize, String) {
    let prefix = displayed
        .chars()
        .zip(target.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let backspaces = displayed.chars().count() - prefix;
    let suffix: String = target.chars().skip(prefix).collect();
    (backspaces, suffix)
}

/// Detect anomalous mid-stream collapses (e.g. a full phrase suddenly replaced
/// by a single word or shrunk by more than half) so partial updates do not
/// wipe already-typed text.
pub fn is_anomalous_partial_shrink(displayed: &str, target: &str) -> bool {
    let disp_chars = displayed.chars().count();
    let targ_chars = target.chars().count();
    if disp_chars < 12 || targ_chars >= disp_chars {
        return false;
    }
    let disp_words = displayed.split_whitespace().count();
    let targ_words = target.split_whitespace().count();
    if disp_words >= 3 && targ_words <= 1 {
        return true;
    }
    let (backspaces, _) = diff_text(displayed, target);
    backspaces > 10 && targ_chars * 2 < disp_chars
}

impl AudioRecorder {
    pub fn start() -> Result<Self> {
        let mut child = spawn_recorder()?;
        let mut stdout = child
            .stdout
            .take()
            .context("recorder stdout was not captured")?;
        let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(SAMPLE_RATE * 5)));
        let buf_ref = Arc::clone(&samples);
        let reader = thread::Builder::new()
            .name("tinytc-audio".into())
            .spawn(move || {
                let mut raw = [0u8; 4096];
                let mut leftover: Option<u8> = None;
                loop {
                    match stdout.read(&mut raw) {
                        Ok(0) => break,
                        Ok(n) => {
                            let mut dst = buf_ref.lock().unwrap_or_else(|e| e.into_inner());
                            let mut i = 0;
                            if let Some(prev) = leftover.take() {
                                if dst.len() < MAX_SAMPLES {
                                    let s = i16::from_le_bytes([prev, raw[0]]);
                                    dst.push(f32::from(s) / 32_768.0);
                                }
                                i = 1;
                            }
                            while i + 1 < n && dst.len() < MAX_SAMPLES {
                                let s = i16::from_le_bytes([raw[i], raw[i + 1]]);
                                dst.push(f32::from(s) / 32_768.0);
                                i += 2;
                            }
                            if i < n {
                                leftover = Some(raw[i]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            })
            .context("cannot spawn audio reader thread")?;
        Ok(Self {
            child,
            samples,
            reader: Some(reader),
        })
    }

    /// Drain newly recorded samples without stopping capture.
    pub fn drain(&self) -> Vec<f32> {
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_empty() {
            return Vec::new();
        }
        std::mem::take(&mut *guard)
    }

    pub fn stop(mut self) -> Vec<f32> {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        let mut guard = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn cancel(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_recorder() -> Result<Child> {
    if let Ok(child) = Command::new("pw-record")
        .args([
            "--raw",
            "--rate",
            "16000",
            "--channels",
            "1",
            "--format",
            "s16",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        return Ok(child);
    }
    Command::new("arecord")
        .args(["-q", "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("neither pw-record nor arecord could be started")
}

// ---------------------------------------------------------------------------
// Offline tinyasr recognizer
// ---------------------------------------------------------------------------

#[cfg(feature = "dictation")]
pub struct Recognizer {
    loaded_pack: String,
    loaded_threads: usize,
    models: Option<tinyasr::Models>,
    lid: Option<tinyasr::lid::Model>,
}

#[cfg(feature = "dictation")]
impl Default for Recognizer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "dictation")]
impl Recognizer {
    pub fn new() -> Self {
        Self {
            loaded_pack: String::new(),
            loaded_threads: 0,
            models: None,
            lid: None,
        }
    }

    fn ensure_loaded(&mut self, cfg: &DictationConfig) -> Result<()> {
        let threads = cfg.threads.max(1);
        if self.models.is_some()
            && self.loaded_pack == cfg.model_pack
            && self.loaded_threads == threads
        {
            return Ok(());
        }
        let paths = model_paths(cfg);
        if !file_nonempty(&paths.asr) || !file_nonempty(&paths.vad) {
            bail!(
                "tinyasr models not found in {} (run: tinytc dictation download)",
                config::asr_dir().display()
            );
        }
        let mut models = tinyasr::Models::load_file(&paths.asr, &paths.vad)
            .map_err(|e| anyhow::anyhow!("tinyasr load failed: {e}"))?;
        models.set_threads(threads);

        let lid = if file_nonempty(&paths.lid) {
            match fs::read(&paths.lid)
                .ok()
                .and_then(|bytes| tinyasr::lid::Model::from_bytes(&bytes).ok())
            {
                Some(mut m) => {
                    if let Ok(vad_bytes) = fs::read(&paths.vad) {
                        let _ = m.set_vad(&vad_bytes);
                    }
                    Some(m)
                }
                None => None,
            }
        } else {
            None
        };

        self.models = Some(models);
        self.lid = lid;
        self.loaded_pack = cfg.model_pack.clone();
        self.loaded_threads = threads;
        Ok(())
    }

    pub fn ensure_ready(&mut self, cfg: &DictationConfig) -> Result<()> {
        self.ensure_loaded(cfg)
    }

    pub fn models(&self) -> Option<&tinyasr::Models> {
        self.models.as_ref()
    }

    pub fn detect_language(&mut self, pcm: &[f32], cfg: &DictationConfig) -> String {
        let Some(models) = self.models.as_ref() else {
            return "ru".to_string();
        };
        let langs = models.langs();
        if !cfg.language.eq_ignore_ascii_case("auto") {
            return cfg.language.clone();
        }
        self.lid
            .as_mut()
            .and_then(|lid| lid.detect(pcm, &langs))
            .map(|(code, _prob)| code)
            .unwrap_or_else(|| {
                if langs.contains(&"ru") {
                    "ru".to_string()
                } else {
                    langs.first().copied().unwrap_or("en").to_string()
                }
            })
    }

    pub fn format_words(
        committed: &[tinyasr::Word],
        open: &[tinyasr::Word],
        tail: &[tinyasr::Word],
    ) -> String {
        let mut out = String::new();
        for w in committed.iter().chain(open).chain(tail) {
            if !out.is_empty() && !w.join {
                out.push(' ');
            }
            out.push_str(&w.text);
        }
        out.trim().to_string()
    }

    pub fn transcribe(&mut self, pcm: &[f32], cfg: &DictationConfig) -> Result<String> {
        if pcm.len() < MIN_SAMPLES {
            return Ok(String::new());
        }
        self.ensure_loaded(cfg)?;
        let lang = self.detect_language(pcm, cfg);
        let models = self.models.as_ref().expect("just loaded");

        let mut tx = tinyasr::Transcription::new(models, &lang, tinyasr::DEFAULT_BEAM)
            .map_err(|e| anyhow::anyhow!("tinyasr transcription init failed: {e}"))?;

        let user_words = config::load_user_words();
        if !user_words.is_empty() {
            let refs: Vec<&str> = user_words.iter().map(String::as_str).collect();
            tx.set_context_phrases(&refs, tinyasr::DEFAULT_CONTEXT_SCORE);
        }

        tx.push(pcm);
        tx.finish();

        let mut out = String::new();
        for piece in tx {
            for word in piece {
                if !out.is_empty() && !word.join {
                    out.push(' ');
                }
                out.push_str(&word.text);
            }
        }
        Ok(out.trim().to_string())
    }
}

#[cfg(not(feature = "dictation"))]
pub struct Recognizer;

#[cfg(not(feature = "dictation"))]
impl Default for Recognizer {
    fn default() -> Self {
        Self
    }
}

#[cfg(not(feature = "dictation"))]
impl Recognizer {
    pub fn new() -> Self {
        Self
    }

    pub fn transcribe(&mut self, _pcm: &[f32], _cfg: &DictationConfig) -> Result<String> {
        bail!("tinyasr support is not compiled in (rebuild with --features dictation)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn hotkey_parsing_and_roundtrip() {
        assert_eq!(parse_keycode("RightAlt"), Some(KeyCode::KEY_RIGHTALT));
        assert_eq!(parse_keycode("KEY_RIGHTALT"), Some(KeyCode::KEY_RIGHTALT));
        assert_eq!(parse_keycode("ctrl"), Some(KeyCode::KEY_LEFTCTRL));
        assert_eq!(parse_keycode("Space"), Some(KeyCode::KEY_SPACE));
        assert_eq!(parse_keycode("f8"), Some(KeyCode::KEY_F8));
        assert_eq!(parse_keycode("nope"), None);
        assert_eq!(format_keycode(KeyCode::KEY_RIGHTALT), "KEY_RIGHTALT");

        let parsed = parse_hotkey(&["Ctrl".into(), "Space".into(), "ctrl".into()]);
        assert_eq!(parsed, vec![KeyCode::KEY_LEFTCTRL, KeyCode::KEY_SPACE]);
        assert!(parse_hotkey(&["Ctrl".into(), "UNKNOWN".into()]).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hold_mode_starts_on_press_and_stops_on_release() {
        let cfg = DictationConfig {
            enabled: true,
            mode: DictationMode::Hold,
            hotkey: vec!["KEY_LEFTCTRL".into(), "KEY_SPACE".into()],
            ..Default::default()
        };
        let mut matcher = HotkeyMatcher::new(&cfg);
        let mut pressed = HashSet::new();

        pressed.insert(KeyCode::KEY_LEFTCTRL);
        assert_eq!(matcher.on_key_change(&pressed, false), None);

        pressed.insert(KeyCode::KEY_SPACE);
        assert_eq!(
            matcher.on_key_change(&pressed, false),
            Some(DictationAction::Start)
        );
        assert!(matcher.is_recording());

        // Still held.
        assert_eq!(matcher.on_key_change(&pressed, false), None);

        // Release one key stops recording.
        pressed.remove(&KeyCode::KEY_SPACE);
        assert_eq!(
            matcher.on_key_change(&pressed, false),
            Some(DictationAction::Stop)
        );
        assert!(!matcher.is_recording());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn toggle_mode_and_esc_cancel() {
        let cfg = DictationConfig {
            enabled: true,
            mode: DictationMode::Toggle,
            hotkey: vec!["KEY_RIGHTALT".into()],
            ..Default::default()
        };
        let mut matcher = HotkeyMatcher::new(&cfg);
        let mut pressed = HashSet::new();

        pressed.insert(KeyCode::KEY_RIGHTALT);
        assert_eq!(
            matcher.on_key_change(&pressed, false),
            Some(DictationAction::Start)
        );
        pressed.remove(&KeyCode::KEY_RIGHTALT);
        assert_eq!(matcher.on_key_change(&pressed, false), None);
        assert!(matcher.is_recording());

        // Second press stops.
        pressed.insert(KeyCode::KEY_RIGHTALT);
        assert_eq!(
            matcher.on_key_change(&pressed, false),
            Some(DictationAction::Stop)
        );
        pressed.remove(&KeyCode::KEY_RIGHTALT);
        assert_eq!(matcher.on_key_change(&pressed, false), None);

        // Esc cancels an active recording.
        pressed.insert(KeyCode::KEY_RIGHTALT);
        assert_eq!(
            matcher.on_key_change(&pressed, false),
            Some(DictationAction::Start)
        );
        pressed.remove(&KeyCode::KEY_RIGHTALT);
        assert_eq!(
            matcher.on_key_change(&pressed, true),
            Some(DictationAction::Cancel)
        );
        assert!(!matcher.is_recording());
    }

    #[test]
    fn diff_text_computes_minimal_utf8_edits() {
        assert_eq!(diff_text("", "привет"), (0, "привет".into()));
        assert_eq!(diff_text("привет", "привет"), (0, "".into()));
        assert_eq!(diff_text("привет", "привет мир"), (0, " мир".into()));
        assert_eq!(diff_text("привт", "привет"), (1, "ет".into()));
        assert_eq!(diff_text("привет мир", "привет"), (4, "".into()));
    }

    #[test]
    fn detects_anomalous_partial_shrink() {
        // Normal short edits.
        assert!(!is_anomalous_partial_shrink("привет мир", "привет"));
        assert!(!is_anomalous_partial_shrink("привет мир как", "привет мир"));
        // Normal end-of-sentence refinement.
        assert!(!is_anomalous_partial_shrink(
            "я сегодня хотел рассказать про программу",
            "я сегодня хотел рассказать про софт"
        ));
        // Anomalous 1-word collapse.
        assert!(is_anomalous_partial_shrink(
            "привет дорогой друг",
            "привет"
        ));
        assert!(is_anomalous_partial_shrink(
            "я сегодня хотел рассказать тебе про одну штуку",
            "штуку"
        ));
        // Anomalous >50% shrink.
        assert!(is_anomalous_partial_shrink(
            "очень длинное предложение из многих слов",
            "два слова"
        ));
        // Growth or equal length.
        assert!(!is_anomalous_partial_shrink("привет", "привет мир"));
        assert!(!is_anomalous_partial_shrink(
            "привет дорогой друг",
            "привет дорогой друг"
        ));
    }
}
