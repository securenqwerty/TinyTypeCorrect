//! Input side: read physical keyboards (and pointer buttons) through evdev,
//! inject corrections through a uinput virtual keyboard. Both work identically
//! on X11, Wayland and a plain TTY because they sit below the display server.

use anyhow::{Context, Result};
use evdev::{uinput::VirtualDevice, AttributeSet, Device, EventType, KeyCode, KeyEvent};
use std::collections::HashSet;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{Keyboard, VIRTUAL_DEVICE_NAME};
use crate::layout::Chord;

#[derive(Debug, Clone, Copy)]
pub struct DeviceEvent {
    pub code: KeyCode,
    pub value: i32,
}

pub enum Message {
    Verdict(crate::daemon::Verdict),
    DictationUpdate { text: String, is_final: bool },
    DictationCancel,
    Key(DeviceEvent, Instant, Option<OwnedFd>),
    /// The reader for this device ended; it can be reopened on the next scan.
    Gone(PathBuf),
}

pub fn is_keyboard(device: &Device) -> bool {
    device
        .supported_keys()
        .map(|keys| {
            keys.contains(KeyCode::KEY_A)
                && keys.contains(KeyCode::KEY_SPACE)
                && keys.contains(KeyCode::KEY_ENTER)
        })
        .unwrap_or(false)
}

/// Mice and touchpads matter too: a click moves the text cursor and must
/// cancel any pending correction.
fn is_pointer(device: &Device) -> bool {
    device
        .supported_keys()
        .map(|keys| keys.contains(KeyCode::BTN_LEFT))
        .unwrap_or(false)
}

fn is_input_device(device: &Device) -> bool {
    is_keyboard(device) || is_pointer(device)
}

/// Currently connected keyboard devices (excluding our own virtual one).
///
/// A single physical keyboard often exposes several event nodes (e.g. one HID
/// interface with LEDs and one without). Only one node per physical device is
/// kept, preferring the one with LED support, so a keypress is never counted
/// twice.
pub fn list_keyboards() -> Vec<(PathBuf, String)> {
    selected_inputs(&[])
        .into_iter()
        .filter(|(_, device)| is_keyboard(device))
        .filter_map(|(path, device)| Some((path, device.name()?.to_string())))
        .collect()
}

fn selected_inputs(allowed: &[String]) -> Vec<(PathBuf, Device)> {
    use std::collections::BTreeMap;
    let mut groups: BTreeMap<String, Vec<(PathBuf, Device)>> = BTreeMap::new();
    for (path, device) in evdev::enumerate() {
        if device.name() == Some(VIRTUAL_DEVICE_NAME) || !is_input_device(&device) {
            continue;
        }
        if !allowed.is_empty() {
            let path_str = path.to_string_lossy();
            let name = device.name().unwrap_or("");
            if !allowed.iter().any(|a| a == name || a == path_str.as_ref()) {
                continue;
            }
        }
        groups
            .entry(group_key(&path, &device))
            .or_default()
            .push((path, device));
    }
    let mut selected = Vec::new();
    for (_, mut devices) in groups {
        devices.sort_by_key(|(_, device)| std::cmp::Reverse(device_score(device)));
        selected.push(devices.remove(0));
    }
    selected.sort_by(|a, b| a.0.cmp(&b.0));
    selected
}

/// Interfaces of one device share the physical path prefix before `/input`.
fn group_key(path: &Path, device: &Device) -> String {
    let name = device.name().unwrap_or("");
    let phys = device.physical_path().unwrap_or("");
    let base = phys.split("/input").next().unwrap_or(phys);
    if base.is_empty() && name.is_empty() {
        // Unknown virtual device: never merge it with an unrelated one.
        return path.display().to_string();
    }
    format!("{base}|{name}")
}

fn device_score(device: &Device) -> (usize, usize) {
    let leds = device
        .supported_leds()
        .map(|l| l.iter().count())
        .unwrap_or(0);
    let keys = device
        .supported_keys()
        .map(|k| k.iter().count())
        .unwrap_or(0);
    (usize::from(leds > 0), keys)
}

/// Spawns reader threads and rescans /dev/input for hot-plugged keyboards.
pub struct DeviceManager {
    readers: HashSet<PathBuf>,
    tx: Sender<Message>,
    allowed: Vec<String>,
    rescan_every: Duration,
    last_scan: Option<Instant>,
}

impl DeviceManager {
    pub fn new(tx: Sender<Message>, keyboard: &Keyboard, rescan_every: Duration) -> Self {
        Self {
            readers: HashSet::new(),
            tx,
            allowed: keyboard.devices.clone(),
            rescan_every,
            last_scan: None,
        }
    }

    pub fn scan_if_due(&mut self) -> bool {
        if self
            .last_scan
            .map(|t| t.elapsed() < self.rescan_every)
            .unwrap_or(false)
        {
            return false;
        }
        self.last_scan = Some(Instant::now());
        self.scan();
        true
    }

    fn scan(&mut self) {
        for (path, device) in selected_inputs(&self.allowed) {
            if self.readers.contains(&path) {
                continue;
            }
            self.readers.insert(path.clone());
            crate::log_debug!(
                "input: opened {} ({})",
                path.display(),
                device.name().unwrap_or("?")
            );
            spawn_reader(path, device, self.tx.clone());
        }
    }

    pub fn handle_gone(&mut self, path: &Path) {
        self.readers.remove(path);
        // A device may have been replaced immediately; scan on the next loop.
        self.last_scan = None;
    }
}

fn spawn_reader(path: PathBuf, mut device: Device, tx: Sender<Message>) {
    let thread_name = format!("tinytc-input-{}", path.display());
    let _ = thread::Builder::new().name(thread_name).spawn(move || {
        // Keep a handle to the actual device, not a reusable eventN path.
        let source = device.as_fd().try_clone_to_owned().ok();
        loop {
            match device.fetch_events() {
                Ok(events) => {
                    for event in events {
                        if event.event_type() != EventType::KEY {
                            continue;
                        }
                        let received = Instant::now();
                        let code = KeyCode(event.code());
                        let space_source = if code == KeyCode::KEY_SPACE && event.value() == 1 {
                            source.as_ref().and_then(|fd| fd.try_clone().ok())
                        } else {
                            None
                        };
                        let message = Message::Key(
                            DeviceEvent {
                                code,
                                value: event.value(),
                            },
                            received,
                            space_source,
                        );
                        if tx.send(message).is_err() {
                            return;
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(Message::Gone(path));
    });
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// End only the physical Space press that triggered a split. Wait for the
/// reader to observe KEY_UP before typing any new spaces via uinput.
pub fn finish_space(source: OwnedFd) -> std::io::Result<()> {
    let mut keyboard = Device::from_fd(source)?;
    if keyboard.get_key_state()?.contains(KeyCode::KEY_SPACE) {
        keyboard.send_events(&[
            *KeyEvent::new(KeyCode::KEY_SPACE, 0),
            *evdev::SynchronizationEvent::new(evdev::SynchronizationCode::SYN_REPORT, 0),
        ])?;
    }
    Ok(())
}

pub struct Injector {
    device: Option<VirtualDevice>,
    delay: Duration,
    #[cfg(test)]
    pub recorded: Option<Vec<KeyCode>>,
}

impl Injector {
    pub fn new(dry_run: bool, delay_ms: u64) -> Result<Self> {
        let delay = Duration::from_millis(delay_ms);
        if dry_run {
            return Ok(Self {
                #[cfg(test)]
                recorded: None,
                device: None,
                delay,
            });
        }
        let mut keys = AttributeSet::<KeyCode>::new();
        for code in 1..=0x2ff {
            keys.insert(KeyCode::new(code));
        }
        let device = VirtualDevice::builder()?
            .name(VIRTUAL_DEVICE_NAME)
            .with_keys(&keys)?
            .build()
            .context("cannot create uinput device: is /dev/uinput writable by this user?")?;
        Ok(Self {
            #[cfg(test)]
            recorded: None,
            device: Some(device),
            delay,
        })
    }

    pub fn is_dry_run(&self) -> bool {
        #[cfg(test)]
        if self.recorded.is_some() {
            return false;
        }
        self.device.is_none()
    }

    pub fn set_delay(&mut self, delay_ms: u64) {
        self.delay = Duration::from_millis(delay_ms);
    }

    pub fn tap(&mut self, key: KeyCode, modifiers: &[KeyCode]) -> Result<()> {
        #[cfg(test)]
        if let Some(recorded) = &mut self.recorded {
            recorded.push(key);
            return Ok(());
        }
        let Some(device) = self.device.as_mut() else {
            return Ok(());
        };
        let mut press: Vec<_> = modifiers.iter().map(|m| *KeyEvent::new(*m, 1)).collect();
        press.push(*KeyEvent::new(key, 1));
        device.emit(&press)?;

        let mut release: Vec<_> = vec![*KeyEvent::new(key, 0)];
        release.extend(modifiers.iter().rev().map(|m| *KeyEvent::new(*m, 0)));
        device.emit(&release)?;

        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        Ok(())
    }

    /// When the physical space is held, keep it in the editor. A second
    /// KEY_SPACE press could otherwise be merged with the physical one.
    pub fn replace(&mut self, backspaces: usize, chords: &[Chord], keep_space: bool) -> Result<()> {
        if keep_space {
            self.tap(KeyCode::KEY_LEFT, &[])?;
            self.backspace(backspaces - 1)?;
            self.type_chords(chords, false)?;
            self.tap(KeyCode::KEY_RIGHT, &[])
        } else {
            self.backspace(backspaces)?;
            self.type_chords(chords, true)
        }
    }

    pub fn backspace(&mut self, count: usize) -> Result<()> {
        for _ in 0..count {
            self.tap(KeyCode::KEY_BACKSPACE, &[])?;
        }
        Ok(())
    }

    pub fn type_chords(&mut self, chords: &[Chord], trailing_space: bool) -> Result<()> {
        for chord in chords {
            self.tap(chord.key, &chord.mods)?;
        }
        if trailing_space {
            self.tap(KeyCode::KEY_SPACE, &[])?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_injector_needs_no_device() {
        let mut injector = Injector::new(true, 0).unwrap();
        assert!(injector.is_dry_run());
        injector.backspace(3).unwrap();
        let chord = Chord {
            key: KeyCode::KEY_A,
            mods: vec![],
        };
        injector.type_chords(&[chord], true).unwrap();
    }

    #[test]
    fn enumerates_devices_without_panicking() {
        // Hardware dependent; just make sure the filter code runs.
        let _ = list_keyboards();
    }
}
