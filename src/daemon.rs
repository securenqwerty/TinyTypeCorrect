//! The `tinytc run` daemon: one input loop, one model worker.

use anyhow::{bail, Context, Result};
use evdev::KeyCode;
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{self, Config, Correction as CorrectionConfig, DictationConfig};
use crate::dictation::{AudioRecorder, DictationAction, HotkeyMatcher, Recognizer};
use crate::engine::{self, WordBuffer};
use crate::input::{DeviceEvent, DeviceManager, Injector, Message};
use crate::layout::{ChordMap, Layout, Stroke};
use crate::memory::UserMemory;
use crate::models::{self, Model};
use crate::util::{run_with_input, split_command};

static RELOAD: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sighup(_: libc::c_int) {
    RELOAD.store(true, Ordering::Relaxed);
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn install_signals() {
    // SAFETY: the handlers only touch atomics, which is async-signal-safe.
    unsafe {
        libc::signal(libc::SIGHUP, on_sighup as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_stop as *const () as libc::sighandler_t);
    }
}

// ---------------------------------------------------------------------------
// Model worker
// ---------------------------------------------------------------------------

struct Timing {
    received: Instant,
    submitted: Instant,
    ready: Instant,
    model: Duration,
}

struct Job {
    received: Instant,
    submitted: Instant,
    generation: u64,
    group: u32,
    word: String,
    trailing: String,
    raw_chars: usize,
    context: String,
    manual_fix_from: Option<String>,
    merge_prev: Option<String>,
    retro_prev: Vec<String>,
}

pub struct Verdict {
    timing: Option<Timing>,
    generation: u64,
    group: Option<u32>,
    word: String,
    context: String,
    manual_fix_from: Option<String>,
    correction: Option<engine::Correction>,
    trailing: String,
    raw_chars: usize,
}

enum WorkerMsg {
    Job(Job),
    Reload {
        models: Vec<Box<dyn Model>>,
        config: CorrectionConfig,
    },
}

fn spawn_worker(verdict_tx: Sender<Message>) -> (SyncSender<WorkerMsg>, thread::JoinHandle<()>) {
    let (job_tx, job_rx) = mpsc::sync_channel::<WorkerMsg>(8);
    let handle = thread::Builder::new()
        .name("tinytc-models".into())
        .spawn(move || {
            let mut models: Vec<Box<dyn Model>> = Vec::new();
            let mut config = CorrectionConfig::default();
            while let Ok(message) = job_rx.recv() {
                match message {
                    WorkerMsg::Reload {
                        models: new_models,
                        config: new_config,
                    } => {
                        models = new_models;
                        config = new_config;
                    }
                    WorkerMsg::Job(job) => {
                        let started = Instant::now();
                        let (mut correction, mut raw_chars, mut out_trailing) =
                            if let Some(prev) = job.merge_prev.as_deref() {
                                if let Some(merged) = engine::try_merge(
                                    &models,
                                    &config,
                                    prev,
                                    &job.word,
                                    &job.context,
                                ) {
                                    (
                                        Some(merged),
                                        prev.chars().count() + 1 + job.raw_chars,
                                        job.trailing.clone(),
                                    )
                                } else {
                                    (
                                        engine::correct(&models, &config, &job.word, &job.context),
                                        job.raw_chars,
                                        job.trailing.clone(),
                                    )
                                }
                            } else {
                                (
                                    engine::correct(&models, &config, &job.word, &job.context),
                                    job.raw_chars,
                                    job.trailing.clone(),
                                )
                            };
                        // Handle wrong-layout words whose last letter is a US punctuation key (e.g. `pyf.` -> `знаю`).
                        if correction.is_none() && !job.trailing.is_empty() {
                            let combined = format!("{}{}", job.word, job.trailing);
                            if let Some(fixed) =
                                engine::try_layout_fix(&models, &config, &combined, false)
                            {
                                correction = Some(fixed);
                                out_trailing.clear();
                            }
                        }
                        // Retroactively fix immediately preceding wrong-layout words (e.g. `yt pyf.` -> `не знаю`).
                        if let Some(corr) = correction.as_mut() {
                            if corr.model == "layout" && !job.retro_prev.is_empty() {
                                let target_cyr = corr
                                    .corrected
                                    .chars()
                                    .any(|c| ('\u{0400}'..='\u{04ff}').contains(&c));
                                let mut prefix_orig = Vec::new();
                                let mut prefix_fixed = Vec::new();
                                for prev in job.retro_prev.iter().rev() {
                                    let Some(pfix) =
                                        engine::try_layout_fix(&models, &config, prev, true)
                                    else {
                                        break;
                                    };
                                    let pfix_cyr = pfix
                                        .corrected
                                        .chars()
                                        .any(|c| ('\u{0400}'..='\u{04ff}').contains(&c));
                                    if pfix_cyr != target_cyr {
                                        break;
                                    }
                                    raw_chars += prev.chars().count() + 1;
                                    prefix_orig.push(prev.clone());
                                    prefix_fixed.push(pfix.corrected);
                                }
                                if !prefix_orig.is_empty() {
                                    prefix_orig.reverse();
                                    prefix_fixed.reverse();
                                    prefix_orig.push(corr.original.clone());
                                    prefix_fixed.push(corr.corrected.clone());
                                    corr.original = prefix_orig.join(" ");
                                    corr.corrected = prefix_fixed.join(" ");
                                }
                            }
                        }
                        let ready = Instant::now();
                        let group = correction.as_ref().map(|_| job.group);
                        if verdict_tx
                            .send(Message::Verdict(Verdict {
                                timing: config.trace_latency.then_some(Timing {
                                    received: job.received,
                                    submitted: job.submitted,
                                    ready,
                                    model: ready - started,
                                }),
                                generation: job.generation,
                                group,
                                word: job.word,
                                context: job.context,
                                manual_fix_from: job.manual_fix_from,
                                correction,
                                trailing: out_trailing,
                                raw_chars,
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
        .expect("cannot spawn model worker");
    (job_tx, handle)
}

// ---------------------------------------------------------------------------
// Dictation worker (lazy model loading: 0 RAM until first dictation)
// ---------------------------------------------------------------------------

enum DictationCmd {
    Start,
    Stop,
    Cancel,
    Reload(DictationConfig),
}

#[cfg(feature = "dictation")]
fn run_streaming_recording(
    cmd_rx: &mpsc::Receiver<DictationCmd>,
    msg_tx: &Sender<Message>,
    cfg: &DictationConfig,
    recognizer: &mut Recognizer,
    rec: AudioRecorder,
) -> Option<DictationCmd> {
    if let Err(err) = recognizer.ensure_ready(cfg) {
        crate::log_error!("dictation load failed: {err:#}");
        let pcm = rec.stop();
        let _ = pcm;
        return None;
    }

    let user_words = config::load_user_words();
    let user_refs: Vec<&str> = user_words.iter().map(String::as_str).collect();
    let mut all_pcm: Vec<f32> = Vec::with_capacity(16_000 * 10);
    let mut chosen_lang: Option<String> = (!cfg.language.eq_ignore_ascii_case("auto"))
        .then(|| cfg.language.clone());
    let mut committed: Vec<tinyasr::Word> = Vec::new();
    let mut partial_open: Vec<tinyasr::Word> = Vec::new();
    let mut partial_tail: Vec<tinyasr::Word> = Vec::new();
    let mut last_emitted = String::new();
    let mut peak_text = String::new();
    let mut had_collapse = false;
    let mut pending_cmd: Option<DictationCmd> = None;

    // Helper to apply tinyasr events and emit incremental updates.
    let apply_events = |events: Vec<tinyasr::Event>,
                        committed: &mut Vec<tinyasr::Word>,
                        open: &mut Vec<tinyasr::Word>,
                        tail: &mut Vec<tinyasr::Word>,
                        last_emitted: &mut String,
                        peak_text: &mut String,
                        had_collapse: &mut bool,
                        is_final: bool| {
        for ev in events {
            match ev {
                tinyasr::Event::Commit(words) => committed.extend(words),
                tinyasr::Event::Replace(words) => *committed = words,
                tinyasr::Event::Partial { open: o, tail: t } => {
                    *open = o;
                    *tail = t;
                }
                tinyasr::Event::Eou { .. } => {}
            }
        }
        if is_final {
            open.clear();
            tail.clear();
        }
        let text = Recognizer::format_words(committed, open, tail);
        if !is_final && !text.is_empty() {
            if crate::dictation::is_anomalous_partial_shrink(peak_text, &text) {
                *had_collapse = true;
                crate::log_debug!(
                    "dictation: suppressed anomalous partial shrink ({} -> {} chars)",
                    peak_text.chars().count(),
                    text.chars().count()
                );
                return;
            }
            if text.chars().count() > peak_text.chars().count() {
                *peak_text = text.clone();
            }
        }
        if is_final || (!text.is_empty() && text != *last_emitted) {
            *last_emitted = text.clone();
            if is_final {
                if !text.is_empty() {
                    let _ = msg_tx.send(Message::DictationUpdate {
                        text,
                        is_final: true,
                    });
                } else {
                    crate::log_info!("dictation: no speech detected");
                }
            } else {
                let _ = msg_tx.send(Message::DictationUpdate {
                    text,
                    is_final: false,
                });
            }
        }
    };

    // Wait until we have a chosen language (immediate for fixed lang, ~0.8s for auto).
    let mut stop_now = false;
    while chosen_lang.is_none() {
        match cmd_rx.recv_timeout(Duration::from_millis(80)) {
            Ok(DictationCmd::Stop) => {
                stop_now = true;
                break;
            }
            Ok(DictationCmd::Cancel) => {
                rec.cancel();
                let _ = msg_tx.send(Message::DictationCancel);
                crate::log_info!("dictation cancelled");
                return None;
            }
            Ok(other) => {
                rec.cancel();
                let _ = msg_tx.send(Message::DictationCancel);
                return Some(other);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                rec.cancel();
                return None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let chunk = rec.drain();
        if !chunk.is_empty() {
            all_pcm.extend_from_slice(&chunk);
        }
        if all_pcm.len() >= 12_800 {
            chosen_lang = Some(recognizer.detect_language(&all_pcm, cfg));
        }
    }

    if stop_now {
        let rem = rec.stop();
        all_pcm.extend_from_slice(&rem);
        match recognizer.transcribe(&all_pcm, cfg) {
            Ok(text) if !text.is_empty() => {
                let _ = msg_tx.send(Message::DictationUpdate {
                    text,
                    is_final: true,
                });
            }
            Ok(_) => crate::log_info!("dictation: no speech detected"),
            Err(err) => crate::log_error!("dictation failed: {err:#}"),
        }
        return None;
    }

    let initial_lang = chosen_lang.expect("chosen");
    let final_override = {
        let Some(models) = recognizer.models() else {
            rec.cancel();
            return None;
        };
        let Ok(mut session) = tinyasr::Session::new(models, &initial_lang, tinyasr::Options::default())
        else {
            rec.cancel();
            return None;
        };
        if !user_refs.is_empty() {
            session.set_context_phrases(&user_refs, tinyasr::DEFAULT_CONTEXT_SCORE);
        }
        if !all_pcm.is_empty() {
            let events = session.push(&all_pcm);
            apply_events(
                events,
                &mut committed,
                &mut partial_open,
                &mut partial_tail,
                &mut last_emitted,
                &mut peak_text,
                &mut had_collapse,
                false,
            );
        }

        let mut cancelled = false;
        loop {
            match cmd_rx.recv_timeout(Duration::from_millis(80)) {
                Ok(DictationCmd::Stop) => break,
                Ok(DictationCmd::Cancel) => {
                    cancelled = true;
                    break;
                }
                Ok(other) => {
                    cancelled = true;
                    pending_cmd = Some(other);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    cancelled = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let chunk = rec.drain();
            if !chunk.is_empty() {
                all_pcm.extend_from_slice(&chunk);
                let events = session.push(&chunk);
                apply_events(
                    events,
                    &mut committed,
                    &mut partial_open,
                    &mut partial_tail,
                    &mut last_emitted,
                    &mut peak_text,
                    &mut had_collapse,
                    false,
                );
            }
        }

        if cancelled {
            rec.cancel();
            let _ = msg_tx.send(Message::DictationCancel);
            crate::log_info!("dictation cancelled");
            return pending_cmd;
        }

        let rem = rec.stop();
        crate::log_info!("dictation stopped ({} samples)", all_pcm.len() + rem.len());
        if !rem.is_empty() {
            all_pcm.extend_from_slice(&rem);
            let events = session.push(&rem);
            for ev in events {
                match ev {
                    tinyasr::Event::Commit(words) => committed.extend(words),
                    tinyasr::Event::Replace(words) => committed = words,
                    tinyasr::Event::Partial { open: o, tail: t } => {
                        partial_open = o;
                        partial_tail = t;
                    }
                    tinyasr::Event::Eou { .. } => {}
                }
            }
        }
        let end_events = session.finish();
        for ev in end_events {
            match ev {
                tinyasr::Event::Commit(words) => committed.extend(words),
                tinyasr::Event::Replace(words) => committed = words,
                tinyasr::Event::Partial { open: o, tail: t } => {
                    partial_open = o;
                    partial_tail = t;
                }
                tinyasr::Event::Eou { .. } => {}
            }
        }
        cfg.language.eq_ignore_ascii_case("auto") && all_pcm.len() >= 16_000
    };

    // If auto-LID on full audio disagrees with the early streaming guess, re-run full pass.
    if final_override {
        let detected = recognizer.detect_language(&all_pcm, cfg);
        if detected != initial_lang {
            if let Ok(text) = recognizer.transcribe(&all_pcm, cfg) {
                if !text.is_empty() {
                    let _ = msg_tx.send(Message::DictationUpdate {
                        text,
                        is_final: true,
                    });
                    return None;
                }
            }
        }
    }

    // If the streaming session collapsed mid-utterance or shrunk anomalously,
    // re-run a clean full-audio transcription to recover any dropped words.
    let session_final = Recognizer::format_words(&committed, &[], &[]);
    if (had_collapse || crate::dictation::is_anomalous_partial_shrink(&peak_text, &session_final))
        && all_pcm.len() >= 16_000
    {
        if let Ok(full_text) = recognizer.transcribe(&all_pcm, cfg) {
            if !full_text.is_empty()
                && full_text.chars().count() >= session_final.chars().count()
            {
                let _ = msg_tx.send(Message::DictationUpdate {
                    text: full_text,
                    is_final: true,
                });
                return None;
            }
        }
    }

    apply_events(
        Vec::new(),
        &mut committed,
        &mut partial_open,
        &mut partial_tail,
        &mut last_emitted,
        &mut peak_text,
        &mut had_collapse,
        true,
    );
    None
}

fn spawn_dictation_worker(
    msg_tx: Sender<Message>,
    initial: DictationConfig,
) -> (SyncSender<DictationCmd>, thread::JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::sync_channel::<DictationCmd>(8);
    let handle = thread::Builder::new()
        .name("tinytc-dictation".into())
        .spawn(move || {
            let mut cfg = initial;
            let mut recorder: Option<AudioRecorder> = None;
            let mut recognizer = Recognizer::new();
            let mut queued_cmd: Option<DictationCmd> = None;
            loop {
                let cmd = match queued_cmd.take() {
                    Some(c) => c,
                    None => match cmd_rx.recv() {
                        Ok(c) => c,
                        Err(_) => break,
                    },
                };
                match cmd {
                    DictationCmd::Reload(new_cfg) => {
                        if let Some(rec) = recorder.take() {
                            rec.cancel();
                        }
                        cfg = new_cfg;
                    }
                    DictationCmd::Cancel => {
                        if let Some(rec) = recorder.take() {
                            rec.cancel();
                            let _ = msg_tx.send(Message::DictationCancel);
                            crate::log_info!("dictation cancelled");
                        }
                    }
                    DictationCmd::Start => {
                        if let Some(rec) = recorder.take() {
                            rec.cancel();
                        }
                        match AudioRecorder::start() {
                            Ok(rec) => {
                                crate::log_info!("dictation recording started");
                                #[cfg(feature = "dictation")]
                                if cfg.streaming {
                                    queued_cmd = run_streaming_recording(
                                        &cmd_rx,
                                        &msg_tx,
                                        &cfg,
                                        &mut recognizer,
                                        rec,
                                    );
                                    continue;
                                }
                                recorder = Some(rec);
                            }
                            Err(err) => crate::log_error!("dictation recorder failed: {err:#}"),
                        }
                    }
                    DictationCmd::Stop => {
                        let Some(rec) = recorder.take() else {
                            continue;
                        };
                        let pcm = rec.stop();
                        crate::log_info!("dictation stopped ({} samples)", pcm.len());
                        match recognizer.transcribe(&pcm, &cfg) {
                            Ok(text) if !text.is_empty() => {
                                crate::log_debug!("dictation result: {text:?}");
                                if msg_tx
                                    .send(Message::DictationUpdate {
                                        text,
                                        is_final: true,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(_) => crate::log_info!("dictation: no speech detected"),
                            Err(err) => crate::log_error!("dictation failed: {err:#}"),
                        }
                    }
                }
            }
            if let Some(rec) = recorder.take() {
                rec.cancel();
            }
        })
        .expect("cannot spawn dictation worker");
    (cmd_tx, handle)
}

// ---------------------------------------------------------------------------
// Input loop state
// ---------------------------------------------------------------------------

const MAX_COMMITTED: usize = 4;
const MEMORY_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Track recently committed words so post-space Backspace can both learn
/// rejections and re-evaluate manually edited typos.
struct CommittedWord {
    /// Text currently on screen for this word (including trailing punctuation and space).
    remaining: String,
    /// Original word before autocorrect, if this word was auto-corrected.
    corrected_from: Option<String>,
    /// Word as committed before the user started backspacing into it.
    initial_word: String,
    /// True once the user deleted at least one alphabetic character.
    edited: bool,
}

impl CommittedWord {
    fn plain(word: &str, trailing: &str) -> Self {
        Self {
            remaining: format!("{word}{trailing} "),
            corrected_from: None,
            initial_word: word.to_owned(),
            edited: false,
        }
    }

    fn corrected(correction: &engine::Correction, trailing: &str) -> Self {
        Self {
            remaining: format!("{}{trailing} ", correction.corrected),
            corrected_from: Some(correction.original.clone()),
            initial_word: correction.corrected.clone(),
            edited: false,
        }
    }
}

struct InputLoop {
    committed: VecDeque<CommittedWord>,
    layout: Layout,
    layout_command: Option<LayoutCommand>,
    buffer: WordBuffer,
    pressed: HashSet<KeyCode>,
    context: VecDeque<String>,
    generation: u64,
    chord_cache: Option<ChordMap>,
    pending: Option<Verdict>,
    desktop: bool,
    space_received: Option<Instant>,
    space_source: Option<OwnedFd>,
    memory: Arc<RwLock<UserMemory>>,
    hotkey: HotkeyMatcher,
    dictation_tx: Option<SyncSender<DictationCmd>>,
    pending_dictation: Option<(String, bool)>,
    streamed_text: String,
    pending_dictation_cancel: bool,
}

impl InputLoop {
    fn new(
        layout: Layout,
        layout_command: Option<LayoutCommand>,
        memory: Arc<RwLock<UserMemory>>,
    ) -> Self {
        Self {
            committed: VecDeque::new(),
            layout,
            layout_command,
            buffer: WordBuffer::new(),
            pressed: HashSet::new(),
            context: VecDeque::new(),
            generation: 0,
            chord_cache: None,
            pending: None,
            desktop: std::env::var_os("WAYLAND_DISPLAY").is_some()
                || std::env::var_os("DISPLAY").is_some(),
            space_received: None,
            space_source: None,
            memory,
            hotkey: HotkeyMatcher::new(&DictationConfig::default()),
            dictation_tx: None,
            pending_dictation: None,
            streamed_text: String::new(),
            pending_dictation_cancel: false,
        }
    }

    pub(crate) fn push_committed(&mut self, entry: CommittedWord) {
        self.committed.push_back(entry);
        while self.committed.len() > MAX_COMMITTED {
            self.committed.pop_front();
        }
    }

    fn clear_committed(&mut self) {
        self.committed.clear();
    }

    fn on_message(
        &mut self,
        message: Message,
        devices: &mut DeviceManager,
        config: &Config,
        worker_tx: &SyncSender<WorkerMsg>,
    ) {
        match message {
            // Wake immediately on completion, but drain queued input first.
            Message::Verdict(verdict) => {
                if verdict.generation == self.generation {
                    self.pending = Some(verdict);
                }
            }
            Message::DictationUpdate { text, is_final } => {
                // Keep latest update; if a final arrives, never overwrite with older partial.
                self.pending_dictation = Some((text, is_final));
            }
            Message::DictationCancel => {
                self.pending_dictation = None;
                self.pending_dictation_cancel = true;
            }
            Message::Gone(path) => devices.handle_gone(&path),
            Message::Key(event, received, source) => {
                if event.code == KeyCode::KEY_SPACE && event.value == 1 {
                    self.space_received = Some(received);
                    self.space_source = source;
                }
                self.on_key(event, config, worker_tx);
            }
        }
    }

    fn on_key(&mut self, event: DeviceEvent, config: &Config, worker_tx: &SyncSender<WorkerMsg>) {
        let code = event.code;
        if is_pointer_button(code) {
            if event.value != 0 {
                // A click moved the cursor somewhere we cannot see.
                self.clear_committed();
                self.buffer.clear();
                self.context.clear();
                self.pending = None;
                self.generation = self.generation.wrapping_add(1);
            }
            return;
        }
        if event.value == 0 {
            if code == KeyCode::KEY_SPACE {
                self.space_source = None;
            }
            // Ignore releases of keys pressed before the daemon started;
            // feeding them to XKB would corrupt the modifier/group state.
            if self.pressed.remove(&code) {
                self.layout.update_key(code, false);
                if config.dictation.enabled {
                    if let Some(action) = self.hotkey.on_key_change(&self.pressed, false) {
                        self.dispatch_dictation(action);
                    }
                }
            }
            return;
        }

        let shortcut = is_shortcut(&self.pressed);
        let text = self.layout.text_for(code);
        let level = self.layout.level_for(code);
        crate::log_debug!(
            "key {code:?} value {} text {text:?} shortcut {shortcut}",
            event.value
        );
        if event.value == 1 {
            self.layout.update_key(code, true);
            self.pressed.insert(code);
            if config.dictation.enabled {
                if let Some(action) = self
                    .hotkey
                    .on_key_change(&self.pressed, code == KeyCode::KEY_ESC)
                {
                    self.dispatch_dictation(action);
                    return;
                }
            }
        }
        if config.dictation.enabled
            && (self.hotkey.is_recording() || self.hotkey.is_combo_down())
        {
            return;
        }

        // A new press (including a modifier or repeat) invalidates the edit.
        self.generation = self.generation.wrapping_add(1);
        self.pending = None;
        if shortcut {
            if code == KeyCode::KEY_BACKSPACE
                && self.buffer.is_empty()
                && (self.pressed.contains(&KeyCode::KEY_LEFTCTRL)
                    || self.pressed.contains(&KeyCode::KEY_RIGHTCTRL))
            {
                // Applications differ in how they treat trailing whitespace.
                // Mark the last committed word as edited/cleared so retyping is tracked.
                if let Some(edit) = self.committed.back_mut() {
                    edit.edited = true;
                    edit.remaining.clear();
                }
            } else {
                self.clear_committed();
            }
            self.buffer.clear();
            self.context.clear();
            return;
        }

        match code {
            KeyCode::KEY_BACKSPACE => {
                if self.buffer.is_empty() {
                    if let Some(edit) = self.committed.back_mut() {
                        match edit.remaining.pop() {
                            Some(c) if c.is_alphabetic() => edit.edited = true,
                            Some(_) => {} // Removing just the separator is not a rejection.
                            None if !edit.edited => {
                                self.committed.pop_back();
                            }
                            None => {} // Keep edited empty entry until the next Space.
                        }
                    }
                    self.context.clear();
                }
                self.buffer.backspace();
            }
            KeyCode::KEY_SPACE => self.on_space(config, worker_tx),
            KeyCode::KEY_ENTER
            | KeyCode::KEY_KPENTER
            | KeyCode::KEY_TAB
            | KeyCode::KEY_ESC
            | KeyCode::KEY_LEFT
            | KeyCode::KEY_RIGHT
            | KeyCode::KEY_UP
            | KeyCode::KEY_DOWN
            | KeyCode::KEY_HOME
            | KeyCode::KEY_END
            | KeyCode::KEY_DELETE
            | KeyCode::KEY_PAGEUP
            | KeyCode::KEY_PAGEDOWN => {
                self.clear_committed();
                self.buffer.clear();
                self.context.clear();
            }
            _ if !text.is_empty() => {
                let stroke = Stroke {
                    keycode: crate::layout::xkb_keycode(code).raw(),
                    level,
                };
                self.buffer.push_text(&text, stroke);
            }
            _ => {}
        }
    }

    fn on_space(&mut self, config: &Config, worker_tx: &SyncSender<WorkerMsg>) {
        let received = self.space_received.take().unwrap_or_else(Instant::now);
        let last_edit = self.committed.pop_back();
        if self.buffer.is_empty() {
            return;
        }
        // Ask the session for the really active layout group when possible:
        // compositors may switch layouts without the XKB key actions we see.
        let mut group = self.layout.group();
        if let Some(command) = &self.layout_command {
            if let Some(queried) = query_layout_group(command) {
                if queried < self.layout.num_layouts() {
                    group = queried;
                }
            }
        }
        let alternate = (group != self.layout.group()).then_some((&self.layout, group));
        let Some(token) = self.buffer.take_word(alternate) else {
            self.context.clear();
            return;
        };
        let mut word = token.word;
        let mut raw_chars = token.raw_chars;
        crate::log_debug!(
            "word boundary: {word:?} group {group} generation {}",
            self.generation
        );
        if config::pause_path().exists() {
            self.context.clear();
            return;
        }
        let mut manual_fix_from = None;
        let mut merge_prev = None;
        let mut retro_prev = Vec::new();
        if let Some(edit) = last_edit {
            if config.correction.fix_layout
                && !edit.edited
                && edit.corrected_from.is_none()
                && edit.remaining == format!("{} ", edit.initial_word)
            {
                for entry in self.committed.iter().rev().take(2) {
                    if entry.edited
                        || entry.corrected_from.is_some()
                        || entry.remaining != format!("{} ", entry.initial_word)
                    {
                        break;
                    }
                    retro_prev.push(entry.initial_word.clone());
                }
                retro_prev.reverse();
                retro_prev.push(edit.initial_word.clone());
            }
            if edit.edited {
                let prefix = edit.remaining.rsplit(' ').next().unwrap_or_default();
                if prefix.chars().all(char::is_alphabetic) {
                    word.insert_str(0, prefix);
                    raw_chars += prefix.chars().count();
                }
                if let Some(orig) = edit.corrected_from {
                    // Case A: user reverted an autocorrection back to the original spelling.
                    if word.to_lowercase() == orig.to_lowercase() {
                        if let Ok(mut mem) = self.memory.write() {
                            mem.record_rejection(&orig, &edit.initial_word);
                        }
                        self.push_committed(CommittedWord::plain(&word, &token.trailing));
                        self.remember(&word, &token.trailing, config.correction.context_words);
                        return;
                    }
                } else if word.to_lowercase() != edit.initial_word.to_lowercase() {
                    // Case B: user manually erased and replaced an uncorrected word.
                    manual_fix_from = Some(edit.initial_word);
                }
            } else if config.correction.merge_words
                && word.chars().all(char::is_alphabetic)
                && edit.remaining == format!("{} ", edit.initial_word)
            {
                merge_prev = Some(edit.initial_word);
            }
        }
        let context = self.context.iter().cloned().collect::<Vec<_>>().join(" ");
        let job = Job {
            received,
            submitted: Instant::now(),
            generation: self.generation,
            group,
            word: word.clone(),
            trailing: token.trailing.clone(),
            raw_chars,
            context,
            manual_fix_from,
            merge_prev,
            retro_prev,
        };
        if worker_tx.try_send(WorkerMsg::Job(job)).is_err() {
            crate::log_debug!("model queue full; dropping correction");
        }
        self.push_committed(CommittedWord::plain(&word, &token.trailing));
        self.remember(&word, &token.trailing, config.correction.context_words);
    }

    fn remember(&mut self, text: &str, trailing: &str, limit: usize) {
        if trailing.contains(['.', '!', '?']) {
            self.context.clear();
            return;
        }
        self.context
            .extend(text.split_whitespace().map(str::to_owned));
        while self.context.len() > limit {
            self.context.pop_front();
        }
    }

    fn apply_verdict(
        &mut self,
        verdict: Verdict,
        injector: &mut Injector,
        config: &CorrectionConfig,
    ) {
        crate::log_debug!(
            "verdict generation {} (current {}): {:?}",
            verdict.generation,
            self.generation,
            verdict.correction
        );
        if verdict.generation != self.generation {
            crate::log_debug!("dropping stale correction");
            return;
        }
        let prev = verdict
            .context
            .split_whitespace()
            .next_back()
            .map(str::to_owned);
        let Some(correction) = verdict.correction.as_ref() else {
            if let Ok(mut mem) = self.memory.write() {
                if let Some(typed) = verdict.manual_fix_from.as_deref() {
                    mem.record_self_correction(typed, &verdict.word, prev.as_deref());
                }
                mem.record_commit(prev.as_deref(), &verdict.word);
            }
            return;
        };
        let held_space = config.instant_replace
            && self.desktop
            && self.pressed.len() == 1
            && self.pressed.contains(&KeyCode::KEY_SPACE);
        if !self.pressed.is_empty() && !held_space {
            self.pending = Some(verdict);
            return;
        }
        let dispatch = Instant::now();
        if config::pause_path().exists() {
            return;
        }
        let mut target_group = verdict.group.unwrap_or_else(|| self.layout.group());
        let (backspaces, text) = replacement(correction, &verdict.trailing, verdict.raw_chars);
        let chords = {
            let map = self.chord_map(target_group);
            if let Some(c) = map.chords_for(&text) {
                Some(c)
            } else if correction.model == "layout" {
                let mut found = None;
                for g in 0..self.layout.num_layouts() {
                    if g == target_group {
                        continue;
                    }
                    let alt = self.layout.chord_map_for_group(g);
                    if let Some(c) = alt.chords_for(&text) {
                        target_group = g;
                        found = Some(c);
                        break;
                    }
                }
                found
            } else {
                None
            }
        };
        let Some(chords) = chords else {
            crate::log_debug!(
                "cannot type {:?} with layout group {target_group}; skipping",
                correction.corrected
            );
            return;
        };
        if target_group != verdict.group.unwrap_or_else(|| self.layout.group())
            && correction.model == "layout"
        {
            if set_kde_layout_group(target_group) {
                if let Some(LayoutCommand::KdeCached(cached)) = &self.layout_command {
                    cached.store(target_group, Ordering::Relaxed);
                }
            }
        }
        if injector.is_dry_run() {
            println!(
                "{}{} -> {}{} ({})",
                correction.original,
                verdict.trailing,
                correction.corrected,
                verdict.trailing,
                correction.model
            );
            return;
        }
        if held_space && correction.corrected.contains(' ') {
            // The seat merges concurrent Space presses. End this one at its
            // source, once, and let the normal release event wake us. Never
            // start deleting before the release has been observed.
            if let Some(source) = self.space_source.take() {
                if let Err(error) = crate::input::finish_space(source) {
                    crate::log_debug!("waiting for physical Space release: {error}");
                }
            }
            self.pending = Some(verdict);
            return;
        }
        let keep_space = held_space;
        let injecting = Instant::now();
        match injector.replace(backspaces, &chords, keep_space) {
            Ok(()) => {
                if let Some(t) = verdict.timing {
                    let done = Instant::now();
                    crate::log_info!(
                        "latency_us input_layout={} queue={} model={} wait={} prepare={} inject={} total={} keep_space={}",
                        (t.submitted - t.received).as_micros(),
                        ((t.ready - t.submitted) - t.model).as_micros(),
                        t.model.as_micros(), (dispatch - t.ready).as_micros(),
                        (injecting - dispatch).as_micros(), (done - injecting).as_micros(),
                        (done - t.received).as_micros(), keep_space
                    );
                }
                if config.respect_retyping {
                    if let Some(last) = self.committed.back_mut() {
                        *last = CommittedWord::corrected(correction, &verdict.trailing);
                    } else {
                        self.push_committed(CommittedWord::corrected(
                            correction,
                            &verdict.trailing,
                        ));
                    }
                }
                if let Ok(mut mem) = self.memory.write() {
                    mem.record_accepted_correction(&correction.original, &correction.corrected);
                    mem.record_commit(prev.as_deref(), &correction.corrected);
                }
                if correction.original.contains(' ') {
                    // Merge or retroactive layout fix replaced multiple words.
                    for old_word in correction.original.split_whitespace().rev() {
                        if self.context.back().is_some_and(|w| w == old_word) {
                            self.context.pop_back();
                        }
                    }
                    self.remember(
                        &correction.corrected,
                        &verdict.trailing,
                        config.context_words,
                    );
                } else if self.context.back() == Some(&correction.original) {
                    self.context.pop_back();
                    self.remember(
                        &correction.corrected,
                        &verdict.trailing,
                        config.context_words,
                    );
                }
                crate::log_debug!(
                    "corrected {}{} -> {}{} ({})",
                    correction.original,
                    verdict.trailing,
                    correction.corrected,
                    verdict.trailing,
                    correction.model
                );
            }
            Err(err) => {
                self.context.clear();
                crate::log_error!("injection failed: {err:#}");
            }
        }
    }

    fn dispatch_dictation(&mut self, action: DictationAction) {
        let Some(tx) = &self.dictation_tx else {
            return;
        };
        let cmd = match action {
            DictationAction::Start => {
                self.buffer.clear();
                self.pending = None;
                self.generation = self.generation.wrapping_add(1);
                DictationCmd::Start
            }
            DictationAction::Stop => DictationCmd::Stop,
            DictationAction::Cancel => DictationCmd::Cancel,
        };
        let _ = tx.try_send(cmd);
    }

    fn apply_dictation_cancel(&mut self, injector: &mut Injector) {
        if has_modifier(&self.pressed) {
            self.pending_dictation_cancel = true;
            return;
        }
        let n = self.streamed_text.chars().count();
        if n > 0 {
            let _ = injector.backspace(n);
            self.streamed_text.clear();
        }
    }

    fn apply_dictation(
        &mut self,
        text: String,
        is_final: bool,
        injector: &mut Injector,
        config: &Config,
    ) {
        // Never inject while modifier keys are held (avoids triggering OS shortcuts).
        if has_modifier(&self.pressed) {
            self.pending_dictation = Some((text, is_final));
            return;
        }
        if config::pause_path().exists() {
            if is_final {
                self.streamed_text.clear();
            }
            return;
        }
        let mut target = text.clone();
        if is_final && config.dictation.trailing_space && !target.ends_with(' ') {
            target.push(' ');
        }
        if !is_final && crate::dictation::is_anomalous_partial_shrink(&self.streamed_text, &target) {
            crate::log_debug!(
                "dictation: ignored anomalous partial shrink on inject ({} -> {} chars)",
                self.streamed_text.chars().count(),
                target.chars().count()
            );
            return;
        }
        let (backspaces, suffix) = crate::dictation::diff_text(&self.streamed_text, &target);
        if backspaces == 0 && suffix.is_empty() {
            if is_final {
                self.streamed_text.clear();
                self.remember(&text, "", config.correction.context_words);
            }
            return;
        }
        let active_group = self
            .layout_command
            .as_ref()
            .and_then(query_layout_group)
            .filter(|&g| g < self.layout.num_layouts())
            .unwrap_or_else(|| self.layout.group());

        let mut target_group = active_group;
        let chords = {
            let map = self.chord_map(active_group);
            if let Some(c) = map.chords_for(&suffix) {
                Some(c)
            } else {
                let mut found = None;
                for g in 0..self.layout.num_layouts() {
                    if g == active_group {
                        continue;
                    }
                    let alt = self.layout.chord_map_for_group(g);
                    if let Some(c) = alt.chords_for(&suffix) {
                        target_group = g;
                        found = Some(c);
                        break;
                    }
                }
                found
            }
        };

        let switched = target_group != active_group && set_kde_layout_group(target_group);
        let mut typed_suffix = String::new();
        let result = (|| -> Result<()> {
            if backspaces > 0 {
                injector.backspace(backspaces)?;
            }
            if let Some(chords) = chords {
                injector.type_chords(&chords, false)?;
                typed_suffix = suffix.clone();
            } else {
                let map = self.chord_map(active_group);
                let mut partial = Vec::new();
                for c in suffix.chars() {
                    if let Some(chord) = map.get(c) {
                        partial.push(chord.clone());
                        typed_suffix.push(c);
                    }
                }
                if !partial.is_empty() {
                    injector.type_chords(&partial, false)?;
                }
            }
            Ok(())
        })();
        if switched {
            let _ = set_kde_layout_group(active_group);
        }
        match result {
            Ok(()) => {
                if is_final {
                    self.streamed_text.clear();
                    self.remember(&text, "", config.correction.context_words);
                    crate::log_info!("dictated {} chars (final)", text.chars().count());
                } else {
                    let keep_chars = self.streamed_text.chars().count().saturating_sub(backspaces);
                    let mut next: String = self.streamed_text.chars().take(keep_chars).collect();
                    next.push_str(&typed_suffix);
                    self.streamed_text = next;
                }
            }
            Err(err) => crate::log_error!("dictation injection failed: {err:#}"),
        }
    }

    fn chord_map(&mut self, group: u32) -> &ChordMap {
        let locked_mods = self.layout.locked_mods();
        let stale = self
            .chord_cache
            .as_ref()
            .map(|map| map.group != group || map.locked_mods != locked_mods)
            .unwrap_or(true);
        if stale {
            self.chord_cache = Some(self.layout.chord_map_for_group(group));
        }
        self.chord_cache.as_ref().expect("just filled")
    }
}

// Keep the common prefix on screen. The final space is sent separately.
fn replacement(
    correction: &engine::Correction,
    trailing: &str,
    raw_chars: usize,
) -> (usize, String) {
    let prefix = correction
        .original
        .chars()
        .zip(correction.corrected.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let mut suffix: String = correction.corrected.chars().skip(prefix).collect();
    suffix.push_str(trailing);
    (raw_chars + 1 - prefix, suffix)
}

fn is_pointer_button(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::BTN_LEFT | KeyCode::BTN_RIGHT | KeyCode::BTN_MIDDLE
    )
}

fn is_shortcut(pressed: &HashSet<KeyCode>) -> bool {
    pressed.iter().any(|code| {
        matches!(
            *code,
            KeyCode::KEY_LEFTCTRL
                | KeyCode::KEY_RIGHTCTRL
                | KeyCode::KEY_LEFTALT
                | KeyCode::KEY_LEFTMETA
                | KeyCode::KEY_RIGHTMETA
        )
    })
}

fn has_modifier(pressed: &HashSet<KeyCode>) -> bool {
    pressed.iter().any(|code| {
        matches!(
            *code,
            KeyCode::KEY_LEFTCTRL
                | KeyCode::KEY_RIGHTCTRL
                | KeyCode::KEY_LEFTALT
                | KeyCode::KEY_RIGHTALT
                | KeyCode::KEY_LEFTMETA
                | KeyCode::KEY_RIGHTMETA
                | KeyCode::KEY_LEFTSHIFT
                | KeyCode::KEY_RIGHTSHIFT
        )
    })
}

// ---------------------------------------------------------------------------
// Active layout group from the session
// ---------------------------------------------------------------------------

const KDE_LAYOUT_UNSET: u32 = u32::MAX;

enum LayoutCommand {
    External { program: String, args: Vec<String> },
    KdeCached(Arc<AtomicU32>),
}

fn spawn_kde_layout_watcher() -> Option<LayoutCommand> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none()
        && std::env::var_os("XDG_RUNTIME_DIR").is_none()
    {
        return None;
    }
    let cached = Arc::new(AtomicU32::new(KDE_LAYOUT_UNSET));
    let writer = Arc::clone(&cached);
    let _ = thread::Builder::new()
        .name("tinytc-kde-layout".into())
        .spawn(move || {
            while !STOP.load(Ordering::Relaxed) {
                let Ok(bus) = dbus::blocking::Connection::new_session() else {
                    writer.store(KDE_LAYOUT_UNSET, Ordering::Relaxed);
                    thread::sleep(Duration::from_secs(1));
                    continue;
                };
                let rule = dbus::message::MatchRule::new_signal(
                    "org.kde.KeyboardLayouts",
                    "layoutChanged",
                )
                .with_path("/Layouts");
                let w = Arc::clone(&writer);
                if bus
                    .add_match(rule, move |(group,): (u32,), _, _| {
                        w.store(group, Ordering::Relaxed);
                        true
                    })
                    .is_err()
                {
                    writer.store(KDE_LAYOUT_UNSET, Ordering::Relaxed);
                    thread::sleep(Duration::from_secs(1));
                    continue;
                }
                let mut synced = false;
                let mut last_probe = Instant::now() - Duration::from_secs(5);
                while !STOP.load(Ordering::Relaxed) {
                    if !synced && last_probe.elapsed() >= Duration::from_millis(1500) {
                        last_probe = Instant::now();
                        let proxy = bus.with_proxy(
                            "org.kde.keyboard",
                            "/Layouts",
                            Duration::from_millis(200),
                        );
                        if let Ok((group,)) = proxy.method_call::<(u32,), _, _, _>(
                            "org.kde.KeyboardLayouts",
                            "getLayout",
                            (),
                        ) {
                            writer.store(group, Ordering::Relaxed);
                            synced = true;
                            crate::log_info!("KDE layout watcher synced (group {group})");
                        }
                    }
                    if bus.process(Duration::from_millis(250)).is_err() {
                        writer.store(KDE_LAYOUT_UNSET, Ordering::Relaxed);
                        thread::sleep(Duration::from_secs(1));
                        break;
                    }
                    if writer.load(Ordering::Relaxed) != KDE_LAYOUT_UNSET {
                        synced = true;
                    }
                }
            }
        });
    Some(LayoutCommand::KdeCached(cached))
}

fn resolve_layout_command(keyboard: &crate::config::Keyboard) -> Option<LayoutCommand> {
    match &keyboard.layout_command {
        Some(command) => {
            split_command(command).map(|(program, args)| LayoutCommand::External { program, args })
        }
        None => spawn_kde_layout_watcher(),
    }
}

fn query_layout_group(command: &LayoutCommand) -> Option<u32> {
    match command {
        LayoutCommand::KdeCached(group) => {
            let v = group.load(Ordering::Relaxed);
            (v != KDE_LAYOUT_UNSET).then_some(v)
        }
        LayoutCommand::External { program, args } => {
            let output = run_with_input(program, args, b"", Duration::from_millis(500)).ok()?;
            if !output.success {
                return None;
            }
            String::from_utf8_lossy(&output.stdout).trim().parse().ok()
        }
    }
}

fn set_kde_layout_group(group: u32) -> bool {
    let Some(_) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") else {
        return false;
    };
    let Ok(bus) = dbus::blocking::Connection::new_session() else {
        return false;
    };
    let proxy = bus.with_proxy("org.kde.keyboard", "/Layouts", Duration::from_millis(100));
    proxy
        .method_call::<(), (u32,), _, _>("org.kde.KeyboardLayouts", "setLayout", (group,))
        .is_ok()
}

// ---------------------------------------------------------------------------
// Daemon
// ---------------------------------------------------------------------------

struct PidFile(PathBuf);

impl PidFile {
    fn create() -> Result<PidFile> {
        let dir = config::runtime_dir();
        fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        let path = config::pid_path();
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(pid) = text.trim().parse::<u32>() {
                if crate::util::pid_alive(pid) {
                    bail!("tinytc is already running (pid {pid})");
                }
            }
        }
        fs::write(&path, std::process::id().to_string())
            .with_context(|| format!("cannot write {}", path.display()))?;
        Ok(PidFile(path))
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub fn run(config_path: Option<PathBuf>, dry_run: bool) -> Result<()> {
    let mut config = Config::load(config_path.as_deref())?;
    crate::log::set_level(&config.general.log_level);
    let log_file = config.general.log_to_file.then(config::debug_log_path);
    crate::log::set_file(log_file.as_deref());
    for warning in config.warnings() {
        crate::log_warn!("{warning}");
    }
    if !config.general.enabled {
        crate::log_info!("disabled in config; nothing to do");
        return Ok(());
    }
    let _pid = if dry_run {
        None
    } else {
        Some(PidFile::create()?)
    };
    install_signals();

    let memory_path = config::user_memory_path();
    let memory = Arc::new(RwLock::new(if config.memory.enabled {
        UserMemory::load(&memory_path, config.memory.clone())
    } else {
        UserMemory::empty(config.memory.clone())
    }));
    let mut state = InputLoop::new(
        Layout::new(&config.keyboard)?,
        resolve_layout_command(&config.keyboard),
        Arc::clone(&memory),
    );
    let mut injector = Injector::new(dry_run, config.correction.typing_delay_ms)?;

    let (message_tx, message_rx) = mpsc::channel::<Message>();
    let (dictation_tx, _dictation_worker) =
        spawn_dictation_worker(message_tx.clone(), config.dictation.clone());
    state.hotkey.update_config(&config.dictation);
    state.dictation_tx = Some(dictation_tx.clone());
    let (worker_tx, _worker) = spawn_worker(message_tx.clone());
    worker_tx
        .send(WorkerMsg::Reload {
            models: models::build_pipeline_with_memory(&config, Some(Arc::clone(&memory))),
            config: config.correction.clone(),
        })
        .expect("worker alive");

    let mut devices = DeviceManager::new(
        message_tx,
        &config.keyboard,
        Duration::from_secs(config.general.device_rescan_secs.max(1)),
    );
    let mut last_memory_save = Instant::now();

    crate::log_info!(
        "started ({} mode), config {}",
        if dry_run { "dry-run" } else { "live" },
        config::read_config_path(config_path.as_deref())
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults".into())
    );
    crate::log_info!(
        "env: desktop={:?} session={:?} wayland={:?} display={:?} layouts={} group={} layout_cmd={}",
        std::env::var("XDG_CURRENT_DESKTOP").ok(),
        std::env::var("XDG_SESSION_TYPE").ok(),
        std::env::var("WAYLAND_DISPLAY").ok(),
        std::env::var("DISPLAY").ok(),
        state.layout.num_layouts(),
        state.layout.group(),
        state.layout_command.is_some()
    );

    while !STOP.load(Ordering::Relaxed) {
        if RELOAD.swap(false, Ordering::Relaxed) {
            match reload(config_path.as_deref(), &worker_tx, &mut injector, &memory) {
                Ok((new_config, new_layout)) => {
                    crate::log::set_level(&new_config.general.log_level);
                    let log_file = new_config.general.log_to_file.then(config::debug_log_path);
                    crate::log::set_file(log_file.as_deref());
                    state.layout_command = resolve_layout_command(&new_config.keyboard);
                    state.hotkey.update_config(&new_config.dictation);
                    let _ = dictation_tx.try_send(DictationCmd::Reload(new_config.dictation.clone()));
                    if new_config.general.log_to_file {
                        crate::log_info!(
                            "debug log recording active: layouts={} group={} layout_cmd={}",
                            new_layout.num_layouts(),
                            new_layout.group(),
                            state.layout_command.is_some()
                        );
                    }
                    config = new_config;
                    state.layout = new_layout;
                    state.chord_cache = None;
                    state.pending = None;
                    state.space_source = None;
                    state.clear_committed();
                    state.context.clear();
                    state.buffer.clear();
                    state.generation = state.generation.wrapping_add(1);
                }
                Err(err) => crate::log_error!("reload failed: {err:#}"),
            }
        }
        devices.scan_if_due();

        if !dry_run
            && config.memory.enabled
            && last_memory_save.elapsed() >= MEMORY_SAVE_INTERVAL
        {
            last_memory_save = Instant::now();
            if let Ok(mut mem) = memory.write() {
                if mem.is_dirty() {
                    if let Err(err) = mem.save_atomic(&memory_path) {
                        crate::log_warn!("memory save failed: {err:#}");
                    }
                }
            }
        }

        match message_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(message) => {
                state.on_message(message, &mut devices, &config, &worker_tx);
                while let Ok(message) = message_rx.try_recv() {
                    state.on_message(message, &mut devices, &config, &worker_tx);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if let Some(verdict) = state.pending.take() {
            state.apply_verdict(verdict, &mut injector, &config.correction);
        }
        if state.pending_dictation_cancel {
            state.pending_dictation_cancel = false;
            state.apply_dictation_cancel(&mut injector);
        }
        if let Some((text, is_final)) = state.pending_dictation.take() {
            state.apply_dictation(text, is_final, &mut injector, &config);
        }
    }

    if !dry_run && config.memory.enabled {
        if let Ok(mut mem) = memory.write() {
            if mem.is_dirty() {
                if let Err(err) = mem.save_atomic(&memory_path) {
                    crate::log_warn!("final memory save failed: {err:#}");
                }
            }
        }
    }

    crate::log_info!("stopped");
    Ok(())
}

fn reload(
    config_path: Option<&std::path::Path>,
    worker_tx: &SyncSender<WorkerMsg>,
    injector: &mut Injector,
    memory: &Arc<RwLock<UserMemory>>,
) -> Result<(Config, Layout)> {
    let config = Config::load(config_path)?;
    crate::log::set_level(&config.general.log_level);
    for warning in config.warnings() {
        crate::log_warn!("{warning}");
    }
    let layout = Layout::new(&config.keyboard)?;
    if let Ok(mut mem) = memory.write() {
        mem.set_config(config.memory.clone());
    }
    let models = models::build_pipeline_with_memory(&config, Some(Arc::clone(memory)));
    worker_tx
        .send(WorkerMsg::Reload {
            models,
            config: config.correction.clone(),
        })
        .map_err(|_| anyhow::anyhow!("model worker stopped"))?;
    injector.set_delay(config.correction.typing_delay_ms);
    crate::log_info!("configuration reloaded");
    Ok((config, layout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_mem() -> Arc<RwLock<UserMemory>> {
        Arc::new(RwLock::new(UserMemory::empty(config::MemoryConfig::default())))
    }

    #[test]
    fn held_space_can_be_preserved_without_another_space_event() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        let mut state = InputLoop::new(Layout::new(&config.keyboard).unwrap(), None, test_mem());
        let mut injector = Injector::new(true, 0).unwrap();
        injector.recorded = Some(Vec::new());
        let verdict = || Verdict {
            generation: 0,
            group: Some(0),
            word: "привт".into(),
            context: String::new(),
            manual_fix_from: None,
            timing: None,
            trailing: ",".into(),
            raw_chars: 6,
            correction: Some(engine::Correction {
                original: "привт".into(),
                corrected: "привет".into(),
                model: "test".into(),
            }),
        };
        state.desktop = true;
        state.pressed.insert(KeyCode::KEY_SPACE);
        state.apply_verdict(verdict(), &mut injector, &config.correction);
        let keys = injector.recorded.take().unwrap();
        assert_eq!(keys.first(), Some(&KeyCode::KEY_LEFT));
        assert_eq!(keys.last(), Some(&KeyCode::KEY_RIGHT));
        assert_eq!(
            keys.iter()
                .filter(|&&k| k == KeyCode::KEY_BACKSPACE)
                .count(),
            2
        );
        assert!(!keys.contains(&KeyCode::KEY_SPACE));
        assert_eq!(&keys[3..5], &[KeyCode::KEY_T, KeyCode::KEY_N]);
        assert!(!state.committed.is_empty());

        injector.recorded = Some(Vec::new());
        for (desktop, instant) in [(false, true), (true, false)] {
            state.desktop = desktop;
            config.correction.instant_replace = instant;
            state.apply_verdict(verdict(), &mut injector, &config.correction);
            assert!(state.pending.take().is_some());
        }
        config.correction.instant_replace = true;
        state.pressed.insert(KeyCode::KEY_LEFTSHIFT);
        state.apply_verdict(verdict(), &mut injector, &config.correction);
        assert!(injector.recorded.as_ref().unwrap().is_empty());
        state.pressed.clear();
        let pending = state.pending.take().unwrap();
        state.apply_verdict(pending, &mut injector, &config.correction);
        let keys = injector.recorded.unwrap();
        assert_eq!(keys.last(), Some(&KeyCode::KEY_SPACE));
        assert!(!keys.contains(&KeyCode::KEY_LEFT));
    }

    #[test]
    #[ignore = "KDE session required; synthetic keys only, no uinput"]
    fn timing_kde_pipeline() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["us".into(), "ru".into()];
        let (tx, rx) = mpsc::channel();
        let (worker, handle) = spawn_worker(tx.clone());
        let mut devices = DeviceManager::new(tx, &config.keyboard, Duration::from_secs(3));
        worker
            .send(WorkerMsg::Reload {
                models: models::build_pipeline(&config),
                config: config.correction.clone(),
            })
            .unwrap();
        let mut injector = Injector::new(true, 0).unwrap();
        injector.recorded = Some(Vec::new());
        for instant in [false, true] {
            config.correction.instant_replace = instant;
            let command = if instant {
                resolve_layout_command(&config.keyboard).unwrap()
            } else {
                LayoutCommand::External {
                    program: "qdbus6".into(),
                    args: vec![
                        "org.kde.keyboard".into(),
                        "/Layouts".into(),
                        "org.kde.KeyboardLayouts.getLayout".into(),
                    ],
                }
            };
            let mut state = InputLoop::new(
                Layout::new(&config.keyboard).unwrap(),
                Some(command),
                test_mem(),
            );
            state.desktop = true;
            let mut totals = Vec::new();
            let mut lookups = Vec::new();
            for _ in 0..21 {
                let start = Instant::now();
                let group = query_layout_group(state.layout_command.as_ref().unwrap()).unwrap();
                lookups.push(start.elapsed());
                let word = if group == 1 { "привт" } else { "teh" };
                for chord in state.chord_map(group).chords_for(word).unwrap() {
                    for value in [1, 0] {
                        state.on_key(
                            DeviceEvent {
                                code: chord.key,
                                value,
                            },
                            &config,
                            &worker,
                        );
                    }
                }
                let start = Instant::now();
                state.on_message(
                    Message::Key(
                        DeviceEvent {
                            code: KeyCode::KEY_SPACE,
                            value: 1,
                        },
                        start,
                        None,
                    ),
                    &mut devices,
                    &config,
                    &worker,
                );
                let message = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                state.on_message(message, &mut devices, &config, &worker);
                let verdict = state.pending.take().unwrap();
                assert!(verdict.correction.is_some());
                state.apply_verdict(verdict, &mut injector, &config.correction);
                if state.pending.is_some() {
                    thread::sleep(Duration::from_millis(75).saturating_sub(start.elapsed()));
                }
                state.on_key(
                    DeviceEvent {
                        code: KeyCode::KEY_SPACE,
                        value: 0,
                    },
                    &config,
                    &worker,
                );
                if let Some(verdict) = state.pending.take() {
                    state.apply_verdict(verdict, &mut injector, &config.correction);
                }
                totals.push(start.elapsed());
                let keys = injector.recorded.as_mut().unwrap();
                assert!(!keys.is_empty());
                keys.clear();
            }
            totals.sort();
            lookups.sort();
            eprintln!(
                "instant={instant} KDE median={:?}, simulated 75ms hold median={:?} p95={:?}",
                lookups[10], totals[10], totals[19]
            );
        }
        drop(worker);
        handle.join().unwrap();
    }

    #[test]
    fn immediate_retype_is_protected_once() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        config.keyboard.options = Some(vec![]);
        let mut state = InputLoop::new(Layout::new(&config.keyboard).unwrap(), None, test_mem());
        let (tx, rx) = mpsc::sync_channel(8);
        let correction = engine::Correction {
            original: "привт".into(),
            corrected: "привет".into(),
            model: "test".into(),
        };
        let key = |state: &mut InputLoop, code, value| {
            state.on_key(DeviceEvent { code, value }, &config, &tx);
        };
        let tap = |state: &mut InputLoop, code| {
            key(state, code, 1);
            key(state, code, 0);
        };
        let retype = |state: &mut InputLoop| {
            for code in [
                KeyCode::KEY_G,
                KeyCode::KEY_H,
                KeyCode::KEY_B,
                KeyCode::KEY_D,
                KeyCode::KEY_N,
                KeyCode::KEY_SPACE,
            ] {
                tap(state, code);
            }
        };
        // Deleting ordinary input must not grant an exemption.
        tap(&mut state, KeyCode::KEY_Z);
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        retype(&mut state);
        assert!(matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "привт"));
        // Deleting a separator alone is not rejecting a replacement.
        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        retype(&mut state);
        assert!(matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "привт"));
        // A new ending must go through the model as part of the full word.
        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        for _ in 0..3 {
            tap(&mut state, KeyCode::KEY_BACKSPACE);
        }
        tap(&mut state, KeyCode::KEY_Z);
        tap(&mut state, KeyCode::KEY_SPACE);
        assert!(
            matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "привя" && job.raw_chars == 5)
        );
        // Ctrl+Backspace on the next word doesn't undo the previous edit.
        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        tap(&mut state, KeyCode::KEY_Z);
        key(&mut state, KeyCode::KEY_LEFTCTRL, 1);
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        key(&mut state, KeyCode::KEY_LEFTCTRL, 0);
        retype(&mut state);
        assert!(matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "привт"));

        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, "!"));
        for _ in 0..8 {
            tap(&mut state, KeyCode::KEY_BACKSPACE);
        }
        retype(&mut state);
        assert_eq!(state.context, ["привт"]);
        assert!(rx.try_recv().is_err());
        retype(&mut state);
        assert!(matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "привт"));

        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        key(&mut state, KeyCode::KEY_LEFTCTRL, 1);
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        key(&mut state, KeyCode::KEY_LEFTCTRL, 0);
        retype(&mut state);
        assert!(rx.try_recv().is_err());

        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        for _ in 0..3 {
            tap(&mut state, KeyCode::KEY_BACKSPACE);
        }
        tap(&mut state, KeyCode::KEY_N);
        tap(&mut state, KeyCode::KEY_SPACE);
        assert_eq!(state.context, ["привт"]);
        assert!(rx.try_recv().is_err());

        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&correction, ""));
        for _ in 0..7 {
            tap(&mut state, KeyCode::KEY_BACKSPACE);
        }
        tap(&mut state, KeyCode::KEY_Z);
        tap(&mut state, KeyCode::KEY_SPACE);
        assert!(matches!(rx.try_recv(), Ok(WorkerMsg::Job(job)) if job.word == "я"));
    }

    #[test]
    fn corrections_keep_one_space_and_punctuation() {
        for (original, corrected, trailing) in [
            ("Приветмир", "Привет мир", "!"),
            ("привт", "привет", ""),
            ("какдела", "как дела", ","),
            ("оопечатка", "опечатка", ""),
        ] {
            let correction = engine::Correction {
                original: original.into(),
                corrected: corrected.into(),
                model: "test".into(),
            };
            let mut text = format!("{original}{trailing} ");
            let (count, suffix) = replacement(&correction, trailing, text.chars().count() - 1);
            for _ in 0..count {
                text.pop().unwrap();
            }
            text.push_str(&suffix);
            text.push(' ');
            assert_eq!(text, format!("{corrected}{trailing} "));
        }
    }

    #[test]
    #[ignore = "requires /dev/uinput; uses a grabbed, isolated Space-only test device"]
    fn split_before_physical_release() -> Result<()> {
        use evdev::{uinput::VirtualDevice, AttributeSet, Device, KeyEvent};
        use std::os::fd::AsFd;

        let mut keys = AttributeSet::new();
        keys.insert(KeyCode::KEY_SPACE);
        let mut source = VirtualDevice::builder()?
            .name("tinytc isolated space test")
            .with_keys(&keys)?
            .build()?;
        let path = source.enumerate_dev_nodes_blocking()?.next().unwrap()?;
        // udev sets the group and permissions asynchronously.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut keyboard = loop {
            match Device::open(&path) {
                Ok(device) => break device,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Err(err) => return Err(err).context("opening isolated keyboard"),
            }
        };
        keyboard.grab()?;
        keyboard.set_nonblocking(true)?;
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        let mut state = InputLoop::new(Layout::new(&config.keyboard)?, None, test_mem());
        state.desktop = true;
        let mut injector = Injector::new(true, 0)?;
        let (tx, _rx) = mpsc::sync_channel(8);
        let (events, _) = mpsc::channel();
        let mut devices = DeviceManager::new(events, &config.keyboard, Duration::from_secs(3));
        for (original, corrected) in [("какдела", "как дела"), ("ялюблютебя", "я люблю тебя")]
        {
            injector.recorded = Some(Vec::new());
            source.emit(&[*KeyEvent::new(KeyCode::KEY_SPACE, 1)])?;
            assert!(keyboard
                .fetch_events()?
                .any(|e| e.event_type() == evdev::EventType::KEY && e.value() == 1));
            state.on_message(
                Message::Key(
                    DeviceEvent {
                        code: KeyCode::KEY_SPACE,
                        value: 1,
                    },
                    Instant::now(),
                    Some(keyboard.as_fd().try_clone_to_owned()?),
                ),
                &mut devices,
                &config,
                &tx,
            );
            let verdict = Verdict {
                generation: state.generation,
                timing: None,
                group: Some(0),
                word: original.into(),
                context: String::new(),
                manual_fix_from: None,
                trailing: String::new(),
                raw_chars: original.chars().count(),
                correction: Some(engine::Correction {
                    original: original.into(),
                    corrected: corrected.into(),
                    model: "test".into(),
                }),
            };
            state.apply_verdict(verdict, &mut injector, &config.correction);
            assert!(injector.recorded.as_ref().unwrap().is_empty());
            // No key-up from the virtual source yet. The release must have
            // gone through evdev and returned to the reader on its own.
            let up = keyboard
                .fetch_events()?
                .find(|e| e.event_type() == evdev::EventType::KEY)
                .unwrap();
            assert_eq!((KeyCode(up.code()), up.value()), (KeyCode::KEY_SPACE, 0));
            state.on_key(
                DeviceEvent {
                    code: KeyCode(up.code()),
                    value: up.value(),
                },
                &config,
                &tx,
            );
            let pending = state.pending.take().unwrap();
            state.apply_verdict(pending, &mut injector, &config.correction);
            let mut text = format!("{original} ");
            for code in injector.recorded.take().unwrap() {
                if code == KeyCode::KEY_BACKSPACE {
                    text.pop().unwrap();
                } else {
                    text.push_str(&state.layout.text_for(code));
                }
            }
            assert_eq!(text, format!("{corrected} "));
            assert!(state.pending.is_none());
            source.emit(&[*KeyEvent::new(KeyCode::KEY_SPACE, 0)])?;
        }
        Ok(())
    }

    #[test]
    fn missing_source_waits_for_release_and_is_cancelled_by_typing() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        let mut state = InputLoop::new(Layout::new(&config.keyboard).unwrap(), None, test_mem());
        let mut injector = Injector::new(true, 0).unwrap();
        injector.recorded = Some(Vec::new());
        state.desktop = true;
        let (tx, _rx) = mpsc::sync_channel(8);
        state.on_key(
            DeviceEvent {
                code: KeyCode::KEY_SPACE,
                value: 1,
            },
            &config,
            &tx,
        );
        state.apply_verdict(
            Verdict {
                timing: None,
                generation: state.generation,
                group: Some(0),
                word: "какдела".into(),
                context: String::new(),
                manual_fix_from: None,
                trailing: String::new(),
                raw_chars: 7,
                correction: Some(engine::Correction {
                    original: "какдела".into(),
                    corrected: "как дела".into(),
                    model: "test".into(),
                }),
            },
            &mut injector,
            &config.correction,
        );
        assert!(state.pending.is_some());
        state.on_key(
            DeviceEvent {
                code: KeyCode::KEY_J,
                value: 1,
            },
            &config,
            &tx,
        );
        assert!(state.pending.is_none());
        assert!(state.chord_map(0).chords_for("как дела").is_some());
        state.remember("как дела", "", 2);
        assert_eq!(state.context, ["как", "дела"]);
        state.remember("сегодня", "?", 2);
        assert!(state.context.is_empty());
    }

    #[test]
    fn space_decodes_only_the_current_word_in_the_session_layout() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["us".into(), "ru".into()];
        config.keyboard.options = Some(vec![]);
        let mut state = InputLoop::new(
            Layout::new(&config.keyboard).unwrap(),
            Some(LayoutCommand::External {
                program: "printf".into(),
                args: vec!["1".into()],
            }),
            test_mem(),
        );
        let (tx, _rx) = mpsc::sync_channel(8);
        let tap = |state: &mut InputLoop, code| {
            for value in [1, 0] {
                state.on_key(DeviceEvent { code, value }, &config, &tx);
            }
        };
        for code in [
            KeyCode::KEY_R,
            KeyCode::KEY_F,
            KeyCode::KEY_R,
            KeyCode::KEY_SPACE, // как
        ] {
            tap(&mut state, code);
        }
        assert_eq!(state.context, ["как"]);
        for code in [
            KeyCode::KEY_A,
            KeyCode::KEY_1,
            KeyCode::KEY_SPACE, // rejected
            KeyCode::KEY_J,
            KeyCode::KEY_I,
            KeyCode::KEY_B,
            KeyCode::KEY_COMMA,
            KeyCode::KEY_R,
            KeyCode::KEY_F,
            KeyCode::KEY_SPACE, // ошибка
            KeyCode::KEY_G,
            KeyCode::KEY_H,
            KeyCode::KEY_B,
            KeyCode::KEY_D,
            KeyCode::KEY_A,
            KeyCode::KEY_BACKSPACE,
            KeyCode::KEY_N, // привт
        ] {
            tap(&mut state, code);
        }
        assert_eq!(state.context, ["ошибка"]);
        tap(&mut state, KeyCode::KEY_SPACE);
        assert_eq!(state.context, ["ошибка", "привт"]);
    }

    #[test]
    fn merge_sends_prev_word_and_replaces_only_space_suffix() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        config.keyboard.options = Some(vec![]);
        let mut state = InputLoop::new(Layout::new(&config.keyboard).unwrap(), None, test_mem());
        let (tx, rx) = mpsc::sync_channel(8);
        let tap = |state: &mut InputLoop, code| {
            for value in [1, 0] {
                state.on_key(DeviceEvent { code, value }, &config, &tx);
            }
        };
        // Type "при " (g h b space)
        for code in [
            KeyCode::KEY_G,
            KeyCode::KEY_H,
            KeyCode::KEY_B,
            KeyCode::KEY_SPACE,
        ] {
            tap(&mut state, code);
        }
        let first = match rx.try_recv().unwrap() {
            WorkerMsg::Job(j) => j,
            _ => panic!("expected job"),
        };
        assert_eq!(first.word, "при");
        assert_eq!(first.merge_prev, None);

        // Type "вет " (d t n space)
        for code in [
            KeyCode::KEY_D,
            KeyCode::KEY_T,
            KeyCode::KEY_N,
            KeyCode::KEY_SPACE,
        ] {
            tap(&mut state, code);
        }
        let second = match rx.try_recv().unwrap() {
            WorkerMsg::Job(j) => j,
            _ => panic!("expected job"),
        };
        assert_eq!(second.word, "вет");
        assert_eq!(second.merge_prev.as_deref(), Some("при"));

        // Verify replacement() keeps the common prefix "при" intact.
        let corr = engine::Correction {
            original: "при вет".into(),
            corrected: "привет".into(),
            model: "dictionary".into(),
        };
        let (backspaces, suffix) = replacement(&corr, "", 7);
        let mut screen = "при вет ".to_string();
        for _ in 0..backspaces {
            screen.pop().unwrap();
        }
        screen.push_str(&suffix);
        screen.push(' ');
        assert_eq!(screen, "привет ");
    }

    #[test]
    fn post_space_backspace_recorrects_and_rejection_suppresses() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        config.keyboard.options = Some(vec![]);
        let mem = test_mem();
        let mut state = InputLoop::new(
            Layout::new(&config.keyboard).unwrap(),
            None,
            Arc::clone(&mem),
        );
        let (tx, rx) = mpsc::sync_channel(8);
        let tap = |state: &mut InputLoop, code| {
            for value in [1, 0] {
                state.on_key(DeviceEvent { code, value }, &config, &tx);
            }
        };
        // Uncorrected word "привя " -> backspace 2 chars (' ' and 'я') -> type 'т' + Space -> "привт"
        state.push_committed(CommittedWord::plain("привя", ""));
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        tap(&mut state, KeyCode::KEY_BACKSPACE);
        tap(&mut state, KeyCode::KEY_N);
        tap(&mut state, KeyCode::KEY_SPACE);
        let job = match rx.try_recv().unwrap() {
            WorkerMsg::Job(j) => j,
            _ => panic!("expected job"),
        };
        assert_eq!(job.word, "привт");
        assert_eq!(job.manual_fix_from.as_deref(), Some("привя"));

        // Rejecting an autocorrection immediately records suppression in UserMemory.
        let corr = engine::Correction {
            original: "привт".into(),
            corrected: "привет".into(),
            model: "dictionary".into(),
        };
        state.committed.clear();
        state.push_committed(CommittedWord::corrected(&corr, ""));
        for _ in 0..7 {
            tap(&mut state, KeyCode::KEY_BACKSPACE);
        }
        for code in [
            KeyCode::KEY_G,
            KeyCode::KEY_H,
            KeyCode::KEY_B,
            KeyCode::KEY_D,
            KeyCode::KEY_N,
            KeyCode::KEY_SPACE,
        ] {
            tap(&mut state, code);
        }
        assert!(mem.read().unwrap().is_protected("привт"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn space_still_triggers_autocorrect_when_dictation_hotkey_uses_space() {
        let mut config = Config::default();
        config.keyboard.layouts = vec!["ru".into()];
        config.keyboard.options = Some(vec![]);
        config.dictation.enabled = true;
        config.dictation.mode = config::DictationMode::Toggle;
        config.dictation.hotkey = vec![
            "KEY_LEFTMETA".into(),
            "KEY_LEFTALT".into(),
            "KEY_SPACE".into(),
        ];
        let mut state = InputLoop::new(Layout::new(&config.keyboard).unwrap(), None, test_mem());
        state.hotkey.update_config(&config.dictation);
        let (tx, rx) = mpsc::sync_channel(8);
        let tap = |state: &mut InputLoop, code| {
            for value in [1, 0] {
                state.on_key(DeviceEvent { code, value }, &config, &tx);
            }
        };
        // Type "привт " without Meta/Alt held.
        for code in [
            KeyCode::KEY_G,
            KeyCode::KEY_H,
            KeyCode::KEY_B,
            KeyCode::KEY_D,
            KeyCode::KEY_N,
            KeyCode::KEY_SPACE,
        ] {
            tap(&mut state, code);
        }
        let job = match rx.try_recv().unwrap() {
            WorkerMsg::Job(j) => j,
            _ => panic!("expected autocorrect job"),
        };
        assert_eq!(job.word, "привт");
    }
}
