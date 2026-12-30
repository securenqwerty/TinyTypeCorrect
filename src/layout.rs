//! Keyboard layout handling: evdev keycode -> typed text, and text -> keys to
//! inject. Based on the same XKB keymap the session uses, so Wayland, X11 and
//! TTY input are all covered without speaking to the display server.

use anyhow::{anyhow, Result};
use evdev::KeyCode as EvKey;
use std::collections::HashMap;
use std::process::Command;
use xkbcommon::xkb::{self, Context, KeyDirection, Keycode as XkbKey, Keymap, State};

use crate::config::Keyboard;

/// One key press captured for later re-decoding in another layout group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stroke {
    pub keycode: u32,
    pub level: u32,
}

/// One key to press, with modifiers that must be held around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub key: EvKey,
    pub mods: Vec<EvKey>,
}

/// Reverse mapping for the layout group currently active.
pub struct ChordMap {
    pub group: u32,
    pub locked_mods: u32,
    map: HashMap<char, Chord>,
}

impl ChordMap {
    pub fn get(&self, c: char) -> Option<&Chord> {
        self.map.get(&c)
    }

    /// Every character must be typeable in the current layout.
    pub fn chords_for(&self, text: &str) -> Option<Vec<Chord>> {
        text.chars().map(|c| self.get(c).cloned()).collect()
    }
}

pub struct Layout {
    keymap: Keymap,
    state: State,
}

impl Layout {
    pub fn new(config: &Keyboard) -> Result<Layout> {
        let rmlvo = rmlvo_from_config(config);
        let ctx = Context::new(0);
        let keymap = Keymap::new_from_names(
            &ctx,
            "evdev",
            &rmlvo.model,
            &rmlvo.layout,
            &rmlvo.variant,
            rmlvo.options,
            0,
        )
        .ok_or_else(|| {
            anyhow!(
                "cannot compile XKB keymap (layout '{}', variant '{}')",
                rmlvo.layout,
                rmlvo.variant
            )
        })?;
        let state = State::new(&keymap);
        Ok(Layout { keymap, state })
    }

    pub fn text_for(&self, code: EvKey) -> String {
        self.state.key_get_utf8(xkb_keycode(code))
    }

    pub fn update_key(&mut self, code: EvKey, down: bool) {
        let direction = if down {
            KeyDirection::Down
        } else {
            KeyDirection::Up
        };
        self.state.update_key(xkb_keycode(code), direction);
    }

    pub fn group(&self) -> u32 {
        self.state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE)
    }

    pub fn num_layouts(&self) -> u32 {
        self.keymap.num_layouts()
    }

    pub fn locked_mods(&self) -> u32 {
        self.state.serialize_mods(xkb::STATE_MODS_LOCKED)
    }

    /// Shift level of a key in the current layout (before the key is applied).
    pub fn level_for(&self, code: EvKey) -> u32 {
        let keycode = xkb_keycode(code);
        let layout = self.state.key_get_layout(keycode);
        self.state.key_get_level(keycode, layout)
    }

    /// Re-decode captured strokes as if layout `group` were active.
    pub fn word_for_group(&self, strokes: &[Stroke], group: u32) -> Option<String> {
        if group >= self.keymap.num_layouts() {
            return None;
        }
        let mut text = String::new();
        for stroke in strokes {
            let syms =
                self.keymap
                    .key_get_syms_by_level(XkbKey::new(stroke.keycode), group, stroke.level);
            if syms.is_empty() {
                return None;
            }
            for sym in syms {
                text.push_str(&xkb::keysym_to_utf8(*sym));
            }
        }
        Some(text)
    }

    /// Build char -> chord for a specific layout group.
    pub fn chord_map_for_group(&self, group: u32) -> ChordMap {
        let group = group.min(self.keymap.num_layouts().saturating_sub(1));
        let locked_mods = self.locked_mods();
        let mut map = HashMap::with_capacity(256);
        const COMBOS: [&[EvKey]; 4] = [
            &[],
            &[EvKey::KEY_LEFTSHIFT],
            &[EvKey::KEY_RIGHTALT],
            &[EvKey::KEY_LEFTSHIFT, EvKey::KEY_RIGHTALT],
        ];
        for raw in self.keymap.min_keycode().raw()..=self.keymap.max_keycode().raw() {
            for mods in COMBOS {
                let mut scratch = State::new(&self.keymap);
                scratch.update_mask(0, 0, locked_mods, group, 0, 0);
                for m in mods {
                    scratch.update_key(xkb_keycode(*m), KeyDirection::Down);
                }
                let text = scratch.key_get_utf8(XkbKey::new(raw));
                let mut chars = text.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    if let Some(key) = ev_keycode(XkbKey::new(raw)) {
                        map.entry(c).or_insert_with(|| Chord {
                            key,
                            mods: mods.to_vec(),
                        });
                    }
                }
            }
        }
        ChordMap {
            group,
            locked_mods,
            map,
        }
    }
}

pub fn xkb_keycode(code: EvKey) -> XkbKey {
    XkbKey::new(code.0 as u32 + 8)
}

pub fn ev_keycode(code: XkbKey) -> Option<EvKey> {
    code.raw()
        .checked_sub(8)
        .and_then(|v| u16::try_from(v).ok())
        .map(EvKey)
}

// ---------------------------------------------------------------------------
// RMLVO discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
struct Rmlvo {
    model: String,
    layout: String,
    variant: String,
    options: Option<String>,
}

fn rmlvo_from_config(config: &Keyboard) -> Rmlvo {
    let detected = detect_rmlvo();
    Rmlvo {
        model: if !config.model.is_empty() {
            config.model.clone()
        } else {
            detected
                .as_ref()
                .map(|d| d.model.clone())
                .unwrap_or_default()
        },
        layout: if !config.layouts.is_empty() {
            config.layouts.join(",")
        } else {
            detected
                .as_ref()
                .map(|d| d.layout.clone())
                .unwrap_or_default()
        },
        variant: if !config.variants.is_empty() {
            config.variants.join(",")
        } else {
            detected
                .as_ref()
                .map(|d| d.variant.clone())
                .unwrap_or_default()
        },
        options: match &config.options {
            Some(options) => Some(options.join(",")),
            None => detected.and_then(|d| d.options),
        },
    }
}

fn detect_rmlvo() -> Option<Rmlvo> {
    // Under Wayland setxkbmap talks to XWayland, which often reports only the
    // currently active layout instead of the full configured list.
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !wayland {
        if let Some(rmlvo) = from_setxkbmap() {
            return Some(rmlvo);
        }
    }
    if let Some(rmlvo) = from_localectl() {
        return Some(rmlvo);
    }
    from_setxkbmap()
}

fn from_setxkbmap() -> Option<Rmlvo> {
    let out = Command::new("setxkbmap").arg("-query").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_setxkbmap(&String::from_utf8_lossy(&out.stdout))
}

fn from_localectl() -> Option<Rmlvo> {
    let out = Command::new("localectl").arg("status").output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_localectl(&String::from_utf8_lossy(&out.stdout))
}

fn parse_setxkbmap(text: &str) -> Option<Rmlvo> {
    let mut rmlvo = Rmlvo::default();
    let mut options = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "layout" => rmlvo.layout = value.to_string(),
            "variant" => rmlvo.variant = value.to_string(),
            "model" => rmlvo.model = value.to_string(),
            "options" if !value.is_empty() => options.push(value.to_string()),
            _ => {}
        }
    }
    if rmlvo.layout.is_empty() {
        return None;
    }
    rmlvo.options = Some(options.join(","));
    Some(rmlvo)
}

fn parse_localectl(text: &str) -> Option<Rmlvo> {
    let mut rmlvo = Rmlvo::default();
    let mut vc_keymap = String::new();
    let mut options = String::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "X11 Layout" => rmlvo.layout = value.to_string(),
            "X11 Variant" => rmlvo.variant = value.to_string(),
            "X11 Model" => rmlvo.model = value.to_string(),
            "X11 Options" => options = value.to_string(),
            "VC Keymap" => vc_keymap = value.to_string(),
            _ => {}
        }
    }
    if rmlvo.layout.is_empty() {
        rmlvo.layout = vc_keymap;
    }
    if rmlvo.layout.is_empty() {
        return None;
    }
    rmlvo.options = Some(options);
    Some(rmlvo)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keyboard(layouts: &[&str]) -> Keyboard {
        Keyboard {
            layouts: layouts.iter().map(|s| s.to_string()).collect(),
            variants: Vec::new(),
            options: Some(Vec::new()),
            model: "pc105".into(),
            devices: Vec::new(),
            layout_command: None,
        }
    }

    #[test]
    fn parses_session_layouts() {
        let x = "rules:      evdev\nmodel:      pc105\nlayout:     us,ru\nvariant:    ,\noptions:    grp:alt_shift_toggle\n";
        let r = parse_setxkbmap(x).unwrap();
        assert_eq!(r.layout, "us,ru");
        assert_eq!(r.options.as_deref(), Some("grp:alt_shift_toggle"));

        let l = "   VC Keymap: ru\n  X11 Layout: us,ru\n   X11 Model: pc105\n X11 Options: grp:alt_shift_toggle\n";
        let r = parse_localectl(l).unwrap();
        assert_eq!(r.layout, "us,ru");
        assert_eq!(r.model, "pc105");
    }

    #[test]
    fn maps_typed_text_and_back() {
        let mut layout = Layout::new(&keyboard(&["us"])).expect("us keymap");
        assert_eq!(layout.text_for(EvKey::KEY_H), "h");
        layout.update_key(EvKey::KEY_H, true);
        layout.update_key(EvKey::KEY_H, false);

        layout.update_key(EvKey::KEY_LEFTSHIFT, true);
        assert_eq!(layout.text_for(EvKey::KEY_H), "H");
        layout.update_key(EvKey::KEY_H, true);
        layout.update_key(EvKey::KEY_H, false);
        layout.update_key(EvKey::KEY_LEFTSHIFT, false);
        assert_eq!(layout.group(), 0);

        let map = layout.chord_map_for_group(layout.group());
        assert_eq!(map.get('h').unwrap().key, EvKey::KEY_H);
        assert_eq!(map.get('H').unwrap().mods, vec![EvKey::KEY_LEFTSHIFT]);
    }

    #[test]
    fn decodes_strokes_in_another_group() {
        let layout = Layout::new(&keyboard(&["us", "ru"])).expect("us,ru keymap");
        let strokes = [Stroke {
            keycode: xkb_keycode(EvKey::KEY_H).raw(),
            level: 0,
        }];
        assert_eq!(layout.num_layouts(), 2);
        assert_eq!(layout.word_for_group(&strokes, 0).as_deref(), Some("h"));
        assert_eq!(layout.word_for_group(&strokes, 1).as_deref(), Some("р"));
        assert!(layout.word_for_group(&strokes, 9).is_none());
    }

    #[test]
    fn tracks_layout_group_switches() {
        let mut keyboard = keyboard(&["us", "ru"]);
        keyboard.options = Some(vec!["grp:alt_shift_toggle".into()]);
        let mut layout = Layout::new(&keyboard).expect("us,ru keymap");
        assert_eq!(layout.group(), 0);
        // Alt+Shift switches to the next group in this XKB configuration.
        layout.update_key(EvKey::KEY_LEFTSHIFT, true);
        layout.update_key(EvKey::KEY_LEFTALT, true);
        layout.update_key(EvKey::KEY_LEFTSHIFT, false);
        layout.update_key(EvKey::KEY_LEFTALT, false);
        assert_eq!(layout.group(), 1);
        assert_eq!(layout.text_for(EvKey::KEY_H), "р");
    }

    #[test]
    fn maps_cyrillic_layout() {
        let layout = Layout::new(&keyboard(&["ru"])).expect("ru keymap");
        let map = layout.chord_map_for_group(layout.group());
        // Russian ЙЦУКЕН: the H key is 'р', the N key is 'т'.
        assert_eq!(map.get('р').unwrap().key, EvKey::KEY_H);
        assert_eq!(map.get('т').unwrap().key, EvKey::KEY_N);
    }
}
