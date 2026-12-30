//! Native Windows daemon using Win32 `WH_KEYBOARD_LL` + `SendInput` Unicode injection.

use anyhow::{bail, Result};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::Console::FreeConsole;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, GetKeyboardState, SendInput, ToUnicodeEx, INPUT,
    INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_LMENU, VK_LWIN, VK_MENU, VK_NEXT,
    VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
    MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

use crate::config::{self, Config};
use crate::engine::{self, WordBuffer};
use crate::layout::Stroke;
use crate::memory::UserMemory;
use crate::models::{self, Model};

const MAX_COMMITTED: usize = 4;
const MEMORY_SAVE_INTERVAL: Duration = Duration::from_secs(30);

struct CommittedWord {
    remaining: String,
    corrected_from: Option<String>,
    initial_word: String,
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

struct WinState {
    config: Config,
    models: Vec<Box<dyn Model>>,
    memory: Arc<RwLock<UserMemory>>,
    buffer: WordBuffer,
    committed: VecDeque<CommittedWord>,
    context: VecDeque<String>,
    dry_run: bool,
    last_save: Instant,
}

static WIN_STATE: OnceLock<RwLock<WinState>> = OnceLock::new();

impl WinState {
    fn push_committed(&mut self, entry: CommittedWord) {
        self.committed.push_back(entry);
        while self.committed.len() > MAX_COMMITTED {
            self.committed.pop_front();
        }
    }

    fn remember(&mut self, text: &str, trailing: &str) {
        if trailing.contains(['.', '!', '?']) {
            self.context.clear();
            return;
        }
        let limit = self.config.correction.context_words;
        self.context
            .extend(text.split_whitespace().map(str::to_owned));
        while self.context.len() > limit {
            self.context.pop_front();
        }
    }

    fn maybe_save_memory(&mut self) {
        if self.dry_run
            || !self.config.memory.enabled
            || self.last_save.elapsed() < MEMORY_SAVE_INTERVAL
        {
            return;
        }
        self.last_save = Instant::now();
        if let Ok(mut mem) = self.memory.write() {
            if mem.is_dirty() {
                if let Err(err) = mem.save_atomic(&config::user_memory_path()) {
                    crate::log_warn!("memory save failed: {err:#}");
                }
            }
        }
    }

    fn on_space(&mut self) {
        let last_edit = self.committed.pop_back();
        if self.buffer.is_empty() {
            return;
        }
        let Some(token) = self.buffer.take_word(None) else {
            self.context.clear();
            return;
        };
        if config::pause_path().exists() || !self.config.general.enabled {
            self.context.clear();
            return;
        }

        let mut word = token.word;
        let mut raw_chars = token.raw_chars;
        let mut manual_fix_from = None;
        let mut merge_prev = None;
        let mut retro_prev = Vec::new();

        if let Some(edit) = last_edit {
            if self.config.correction.fix_layout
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
                    if word.to_lowercase() == orig.to_lowercase() {
                        if let Ok(mut mem) = self.memory.write() {
                            mem.record_rejection(&orig, &edit.initial_word);
                        }
                        self.push_committed(CommittedWord::plain(&word, &token.trailing));
                        self.remember(&word, &token.trailing);
                        self.maybe_save_memory();
                        return;
                    }
                } else if word.to_lowercase() != edit.initial_word.to_lowercase() {
                    manual_fix_from = Some(edit.initial_word);
                }
            } else if self.config.correction.merge_words
                && word.chars().all(char::is_alphabetic)
                && edit.remaining == format!("{} ", edit.initial_word)
            {
                merge_prev = Some(edit.initial_word);
            }
        }

        let context = self.context.iter().cloned().collect::<Vec<_>>().join(" ");
        let prev = self.context.back().cloned();
        let mut out_trailing = token.trailing.clone();
        let (mut correction, mut total_chars) = if let Some(p) = merge_prev.as_deref() {
            if let Some(merged) =
                engine::try_merge(&self.models, &self.config.correction, p, &word, &context)
            {
                (Some(merged), p.chars().count() + 1 + raw_chars)
            } else {
                (
                    engine::correct(&self.models, &self.config.correction, &word, &context),
                    raw_chars,
                )
            }
        } else {
            (
                engine::correct(&self.models, &self.config.correction, &word, &context),
                raw_chars,
            )
        };

        if correction.is_none() && !token.trailing.is_empty() {
            let combined = format!("{word}{}", token.trailing);
            if let Some(fixed) =
                engine::try_layout_fix(&self.models, &self.config.correction, &combined, false)
            {
                correction = Some(fixed);
                out_trailing.clear();
            }
        }

        if let Some(corr) = correction.as_mut() {
            if corr.model == "layout" && !retro_prev.is_empty() {
                let target_cyr = corr
                    .corrected
                    .chars()
                    .any(|c| ('\u{0400}'..='\u{04ff}').contains(&c));
                let mut prefix_orig = Vec::new();
                let mut prefix_fixed = Vec::new();
                for p in retro_prev.iter().rev() {
                    let Some(pfix) =
                        engine::try_layout_fix(&self.models, &self.config.correction, p, true)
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
                    total_chars += p.chars().count() + 1;
                    prefix_orig.push(p.clone());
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

        self.push_committed(CommittedWord::plain(&word, &token.trailing));
        self.remember(&word, &token.trailing);

        let Some(corr) = correction else {
            if let Ok(mut mem) = self.memory.write() {
                if let Some(typed) = manual_fix_from.as_deref() {
                    mem.record_self_correction(typed, &word, prev.as_deref());
                }
                mem.record_commit(prev.as_deref(), &word);
            }
            self.maybe_save_memory();
            return;
        };

        if self.dry_run {
            println!(
                "{}{} -> {}{} ({})",
                corr.original, out_trailing, corr.corrected, out_trailing, corr.model
            );
            return;
        }

        let prefix = corr
            .original
            .chars()
            .zip(corr.corrected.chars())
            .take_while(|(a, b)| a == b)
            .count();
        let mut suffix: String = corr.corrected.chars().skip(prefix).collect();
        suffix.push_str(&out_trailing);
        suffix.push(' ');
        let backspaces = total_chars + 1 - prefix;
        inject_replacement(backspaces, &suffix);

        if self.config.correction.respect_retyping {
            if let Some(last) = self.committed.back_mut() {
                *last = CommittedWord::corrected(&corr, &out_trailing);
            }
        }
        if let Ok(mut mem) = self.memory.write() {
            mem.record_accepted_correction(&corr.original, &corr.corrected);
            mem.record_commit(prev.as_deref(), &corr.corrected);
        }
        if corr.original.contains(' ') {
            for old_word in corr.original.split_whitespace().rev() {
                if self.context.back().is_some_and(|w| w == old_word) {
                    self.context.pop_back();
                }
            }
            self.remember(&corr.corrected, &out_trailing);
        } else if self.context.back() == Some(&corr.original) {
            self.context.pop_back();
            self.remember(&corr.corrected, &out_trailing);
        }
        self.maybe_save_memory();
    }
}

fn is_down(vk: i32) -> bool {
    // SAFETY: read-only Win32 key state query.
    unsafe { (GetAsyncKeyState(vk) as u16) & 0x8000 != 0 }
}

fn has_shortcut_mod() -> bool {
    is_down(VK_CONTROL as i32)
        || is_down(VK_MENU as i32)
        || is_down(VK_LMENU as i32)
        || is_down(VK_RMENU as i32)
        || is_down(VK_LWIN as i32)
        || is_down(VK_RWIN as i32)
}

fn translate_vk(vk: u32, scan: u32) -> String {
    let mut state = [0u8; 256];
    // SAFETY: queries current thread keyboard state and foreground window layout.
    unsafe {
        if GetKeyboardState(state.as_mut_ptr()) == 0 {
            return String::new();
        }
        if is_down(VK_SHIFT as i32) {
            state[VK_SHIFT as usize] = 0x80;
        }
        let hwnd = GetForegroundWindow();
        let tid = if hwnd != null_mut() {
            GetWindowThreadProcessId(hwnd, null_mut())
        } else {
            0
        };
        let hkl = GetKeyboardLayout(tid);
        let mut buf = [0u16; 8];
        // Flag 4 (Win10+): do not modify kernel dead-key state.
        let n = ToUnicodeEx(vk, scan, state.as_ptr(), buf.as_mut_ptr(), buf.len() as i32, 4, hkl);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        }
    }
}

fn make_vk_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn make_unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn inject_replacement(backspaces: usize, text: &str) {
    let mut events = Vec::with_capacity(backspaces * 2 + text.len() * 2);
    for _ in 0..backspaces {
        events.push(make_vk_input(VK_BACK, false));
        events.push(make_vk_input(VK_BACK, true));
    }
    for unit in text.encode_utf16() {
        events.push(make_unicode_input(unit, false));
        events.push(make_unicode_input(unit, true));
    }
    if !events.is_empty() {
        // SAFETY: valid contiguous INPUT slice sent to Win32 SendInput.
        unsafe {
            SendInput(
                events.len() as u32,
                events.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            );
        }
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && (wparam == WM_KEYDOWN as WPARAM || wparam == WM_SYSKEYDOWN as WPARAM) {
        let info = &*(lparam as *const KBDLLHOOKSTRUCT);
        // Ignore our own SendInput events to prevent feedback loops.
        if (info.flags & LLKHF_INJECTED) == 0 {
            if let Some(lock) = WIN_STATE.get() {
                if let Ok(mut st) = lock.write() {
                    let vk = info.vkCode as u16;
                    if has_shortcut_mod() {
                        if vk == VK_BACK && st.buffer.is_empty() && is_down(VK_CONTROL as i32) {
                            if let Some(edit) = st.committed.back_mut() {
                                edit.edited = true;
                                edit.remaining.clear();
                            }
                        } else {
                            st.committed.clear();
                        }
                        st.buffer.clear();
                        st.context.clear();
                    } else {
                        match vk {
                            VK_BACK => {
                                if st.buffer.is_empty() {
                                    if let Some(edit) = st.committed.back_mut() {
                                        match edit.remaining.pop() {
                                            Some(c) if c.is_alphabetic() => edit.edited = true,
                                            Some(_) => {}
                                            None if !edit.edited => {
                                                st.committed.pop_back();
                                            }
                                            None => {}
                                        }
                                    }
                                    st.context.clear();
                                }
                                st.buffer.backspace();
                            }
                            VK_SPACE => st.on_space(),
                            VK_RETURN | VK_TAB | VK_ESCAPE | VK_LEFT | VK_RIGHT | VK_UP
                            | VK_DOWN | VK_HOME | VK_END | VK_DELETE | VK_PRIOR | VK_NEXT => {
                                st.committed.clear();
                                st.buffer.clear();
                                st.context.clear();
                            }
                            _ => {
                                let text = translate_vk(info.vkCode, info.scanCode);
                                if !text.is_empty() {
                                    st.buffer.push_text(&text, Stroke::default());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}

pub fn run(config_path: Option<PathBuf>, dry_run: bool) -> Result<()> {
    let _instance_guard = if !dry_run {
        // Hide console window when launched from Start Menu / Autostart.
        unsafe {
            FreeConsole();
        }
        let mutex_name: Vec<u16> = "Local\\TinyTypeCorrectSingleInstance"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: valid null-terminated UTF-16 mutex name.
        let handle: HANDLE = unsafe { CreateMutexW(null_mut(), 0, mutex_name.as_ptr()) };
        if !handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(());
        }
        Some(handle)
    } else {
        None
    };

    let config = Config::load(config_path.as_deref())?;
    crate::log::set_level(&config.general.log_level);
    if !config.general.enabled {
        crate::log_info!("disabled in config; nothing to do");
        if let Some(h) = _instance_guard {
            if !h.is_null() {
                unsafe { CloseHandle(h) };
            }
        }
        return Ok(());
    }

    if !dry_run {
        crate::update::spawn_windows_update_checker();
    }

    let memory_path = config::user_memory_path();
    let memory = Arc::new(RwLock::new(if config.memory.enabled {
        UserMemory::load(&memory_path, config.memory.clone())
    } else {
        UserMemory::empty(config.memory.clone())
    }));
    let models = models::build_pipeline_with_memory(&config, Some(Arc::clone(&memory)));

    let _ = WIN_STATE.set(RwLock::new(WinState {
        config,
        models,
        memory,
        buffer: WordBuffer::new(),
        committed: VecDeque::new(),
        context: VecDeque::new(),
        dry_run,
        last_save: Instant::now(),
    }));

    // SAFETY: registers a low-level keyboard hook on this thread's message loop.
    let hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), null_mut(), 0) };
    if hook == null_mut() {
        bail!("SetWindowsHookExW(WH_KEYBOARD_LL) failed");
    }
    crate::log_info!(
        "started on Windows ({} mode)",
        if dry_run { "dry-run" } else { "live" }
    );

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        UnhookWindowsHookEx(hook);
    }

    if let Some(lock) = WIN_STATE.get() {
        if let Ok(st) = lock.read() {
            if !st.dry_run && st.config.memory.enabled {
                if let Ok(mut mem) = st.memory.write() {
                    if mem.is_dirty() {
                        let _ = mem.save_atomic(&memory_path);
                    }
                }
            }
        }
    }
    if let Some(h) = _instance_guard {
        if !h.is_null() {
            unsafe { CloseHandle(h) };
        }
    }
    Ok(())
}
