# TinyTypeCorrect

[![CI](https://github.com/securenqwerty/TinyTypeCorrect/actions/workflows/ci.yml/badge.svg)](https://github.com/securenqwerty/TinyTypeCorrect/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/securenqwerty/TinyTypeCorrect?label=Release)](https://github.com/securenqwerty/TinyTypeCorrect/releases/latest)
[![AUR](https://img.shields.io/aur/version/tinytc?label=AUR%20tinytc&cacheSeconds=300)](https://aur.archlinux.org/packages/tinytc)
![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust)
![Linux](https://img.shields.io/badge/Linux-Wayland%20%7C%20X11%20%7C%20TTY-blue?logo=linux)
![License](https://img.shields.io/badge/License-MIT-green)

System-wide typing autocorrect, wrong-layout switcher, and offline voice dictation for Linux — written in pure Rust. It reads physical keyboards via `evdev` and injects minimal edits via `uinput`, so it behaves identically on **Wayland**, **X11**, and a plain **TTY**.

```text
teh        -> the         (dictionary)
recieve    -> receive     (dictionary)
привт      -> привет      (dictionary)
досбавь    -> добавь      (dictionary)
при вет    -> привет      (merge accidental space)
какдела    -> как дела    (split missing space)
helloworld -> hello world (split missing space)
привет,мир -> привет, мир (punctuation spacing)
ПРивет     -> Привет      (double Shift)
пРИВЕТ     -> Привет      (Caps Lock + Shift)
ghbdtn     -> привет      (wrong layout EN -> RU)
vj;tn      -> может       (wrong layout EN -> RU)
yt pyf.    -> не знаю     (retroactive multi-word layout fix)
руддщ      -> hello       (wrong layout RU -> EN)
```

---

## Features

- **Wayland, X11, and TTY:** works below the display server using `evdev`, `uinput`, and `xkbcommon`.
- **Fast pure-Rust autocorrect:** compact `fst` + Levenshtein automaton index with an `O(1)` QWERTY/ЙЦУКЕН spatial keyboard model, stack-allocated weighted Damerau–Levenshtein distance, Russian morphology (`spellbook` + LibreOffice `ru_RU`), and English inflection guards.
- **Spacing & capitalization fixes:**
  - splits merged words (`какдела`, `helloworld`), with a joint phrase/typo decoder (`привтмир -> привет мир`);
  - removes accidental spaces inside words (`при вет -> привет`) without touching valid word pairs;
  - restores missing spaces after punctuation (`привет,мир -> привет, мир`) while preserving domains and filenames (`google.com`, `main.rs`, `config.toml`);
  - fixes accidental double Shift (`ПРивет`) and inverted Caps Lock (`пРИВЕТ`) without touching `iPhone`, `GitHub`, or short acronyms (`API`, `SQL`, `URL`).
- **Smart wrong-layout switcher (`fix_layout`):** converts `ghbdtn -> привет`, `vj;tn -> может`, `pyf. -> знаю`, `руддщ -> hello`, retroactively fixes short prefix words (`yt pyf. -> не знаю`), and switches the active KDE layout automatically via D-Bus.
- **Adaptive user memory with decay:** immediately suppresses repeated corrections after a manual undo in the current session, learns persistent preferences after a configurable threshold, learns personal unigrams/bigrams for context, and decays exponentially over words and days so memory never fossilizes.
- **Offline streaming voice dictation:** powered by vendored source-only [`tinyasr`](https://github.com/dkaraush/tinyasr) (INT4 Zipformer + Silero VAD + `tinylid` language detection). Supports **hold** (push-to-talk) and **toggle** modes, configurable key combinations, live streaming partial text with full-context final refinement, and `Esc` cancellation.
- **Native settings GUI (`tinytc-gui`):** minimalist GTK4 + Libadwaita (`AdwPreferencesWindow`) app covering daemon status, autocorrect toggles, live preview, dictionary/user words, adaptive memory, dictation & hotkey capture, and keyboard diagnostics.
- **Pluggable models:** built-in dictionary, Hunspell, any OpenAI-compatible LLM endpoint, or any external command.

---

## Install

### Arch Linux (AUR)

| Package | Description |
| --- | --- |
| **[`tinytc`](https://aur.archlinux.org/packages/tinytc)** | Default meta-package (installs `tinytc-bin`) |
| **[`tinytc-bin`](https://aur.archlinux.org/packages/tinytc-bin)** | Pre-built binary (no Rust compilation needed) |
| **[`tinytc-git`](https://aur.archlinux.org/packages/tinytc-git)** | Builds the latest commit from `main` |

```sh
yay -S tinytc       # pre-built binary (recommended)
# or
yay -S tinytc-bin   # pre-built binary directly
# or
yay -S tinytc-git   # build latest git from source
```

Or build the unified package locally from this repository:

```sh
BUILDDIR=/tmp/makepkg ./packaging/build-package.sh
sudo pacman -U packaging/tinytypecorrect-0.1.1-1-x86_64.pkg.tar.zst
```

### Prebuilt packages

Download ready-to-use builds from **[GitHub Releases](https://github.com/securenqwerty/TinyTypeCorrect/releases)**:
- Arch Linux (`.pkg.tar.zst`)
- Debian / Ubuntu / Mint (`.deb`)
- Fedora / RHEL (`.rpm`)
- Portable Linux (`x86_64`, `.tar.gz`)
- Windows 64-bit & 32-bit installer (`TinyTypeCorrect-Setup.exe`)

Add your user to the `input` group (once, then log out and back in):

```sh
sudo usermod -aG input "$USER"
systemctl --user enable --now tinytc
```

### From source

Requirements: a C toolchain, `pkg-config`, `libxkbcommon`, `libdbus-1`, and optionally `gtk4` + `libadwaita` (for `tinytc-gui`).

```sh
# Full build (tinytc + tinytc-gui + offline dictation)
cargo build --release --locked

# Headless CLI/daemon only (no GTK4, no tinyasr)
cargo build --release --locked --no-default-features
```

---

## Usage

### GUI

Launch **TinyTypeCorrect** from your application menu or run:

```sh
tinytc-gui
```

All changes save atomically to `~/.config/tinytc/config.toml` and reload the running daemon via `SIGHUP`.

### CLI

| Command | Purpose |
| --- | --- |
| `tinytc run [--dry-run]` | Run the daemon |
| `tinytc check WORD [--context TEXT] [--json]` | Test the correction pipeline on a word |
| `tinytc config path\|show\|init\|get\|set\|unset\|edit` | Read and update configuration |
| `tinytc models list\|use\|enable\|disable\|test` | Manage correction models |
| `tinytc words add\|remove\|list` | Manage user dictionary |
| `tinytc memory stats\|forget\|reset` | Inspect or reset adaptive memory |
| `tinytc dictation status\|download` | Check or download TinyASR models |
| `tinytc devices` | List visible keyboard devices |
| `tinytc status` | Show daemon and config status |
| `tinytc pause` / `tinytc resume` | Pause/resume corrections at runtime |

### Offline Voice Dictation

```sh
tinytc dictation download                                # downloads to ~/.local/share/tinytc/asr/
tinytc config set dictation.enabled true
tinytc config set dictation.mode toggle                  # hold | toggle
tinytc config set dictation.hotkey '["KEY_F8"]'          # any KEY_* combo
```

> For live streaming text during speech, use `mode = "toggle"` or a hotkey without modifiers (`Meta`/`Alt`/`Ctrl`/`Shift`), since `uinput` defers injection while modifiers are held to avoid triggering OS shortcuts.

---

## Configuration

Config resolution order:

1. `--config PATH`
2. `~/.config/tinytc/config.toml`
3. `/etc/tinytc/config.toml`
4. built-in defaults

Key toggles in `[correction]` (all `true` by default):

```toml
merge_words = true             # при вет -> привет
fix_punctuation_spacing = true # привет,мир -> привет, мир
fix_double_caps = true         # ПРивет -> Привет
fix_inverted_caps = true       # пРИВЕТ -> Привет
fix_layout = true              # ghbdtn -> привет, руддщ -> hello
respect_retyping = true        # stop fighting manual reverts
instant_replace = true         # replace before physical Space release
```

---

## Architecture

```text
src/
├── bin/tinytc-gui.rs          # Native GTK4 + Libadwaita settings app
├── cli.rs                     # CLI commands
├── config.rs                  # TOML config, paths, atomic save, SIGHUP reload
├── daemon.rs                  # Input loop, worker threads, dictation & KDE D-Bus sync
├── dictation.rs               # Hotkey state machine, pw-record/arecord capture, tinyasr wrapper
├── engine.rs                  # Word buffering, caps, punctuation spacing, merge & layout pipeline
├── input.rs                   # evdev reader & uinput virtual keyboard injector
├── layout.rs                  # XKB keymap tracking and reverse chord mapping
├── memory.rs                  # Adaptive user memory with exponential decay
├── models/
│   ├── dictionary.rs          # FST + Levenshtein + Spellbook + layout_fix + can_merge
│   ├── dictionary/decoder.rs  # Joint word-boundary & typo beam decoder
│   ├── dictionary/spatial.rs  # O(1) QWERTY/ЙЦУКЕН geometry, weighted DP, layout converter
│   ├── command.rs             # External command / Hunspell adapter
│   └── llm.rs                 # OpenAI-compatible HTTP adapter (via curl)
└── scenarios.rs               # End-to-end scenario test suite
vendor/tinyasr/                # Source-only vendored dkaraush/tinyasr (Apache-2.0)
```

---

## Privacy & Permissions

- Autocorrect and voice dictation run **100% locally and offline** by default.
- Reading `/dev/input/event*` and writing `/dev/uinput` requires membership in the `input` group (standard for system-wide Linux typing tools).
- Password fields cannot be detected automatically; use `tinytc pause` when needed.

---

## Licenses & Attribution

- **TinyTypeCorrect:** MIT License — see [LICENSE](LICENSE).
- **tinyasr:** Apache-2.0 License — [dkaraush/tinyasr](https://github.com/dkaraush/tinyasr), vendored source-only in `vendor/tinyasr/` (see `vendor/tinyasr/LICENSE`).
- **FrequencyWords:** MIT License — [hermitdave/FrequencyWords](https://github.com/hermitdave/FrequencyWords) (`data/LICENSE.frequencywords`).
- **Russian dictionary (`ru_RU.dic` / `ru_RU.aff`):** [LibreOffice dictionaries](https://github.com/LibreOffice/dictionaries/tree/master/ru_RU) (`data/LICENSE.ru_RU`), read locally via [Spellbook](https://github.com/helix-editor/spellbook).
