//! Minimalist native Linux settings app for TinyTypeCorrect (GTK4 + Libadwaita).
//! Follows system theme, spacing, typography, and HIG preferences patterns.

use libadwaita as adw;
use libadwaita::gio;
use libadwaita::gtk::{self, gdk, glib};
use adw::prelude::*;
use std::cell::RefCell;
use std::fs;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use tinytypecorrect::config::{self, Config, DictationMode, DictionaryConfig, ModelConfig};
use tinytypecorrect::dictation;
use tinytypecorrect::engine;
use tinytypecorrect::input;
use tinytypecorrect::memory::UserMemory;
use tinytypecorrect::models::{self, Model};

const APP_ID: &str = "io.github.tinytypecorrect.Settings";

fn main() {
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();
    app.connect_activate(build_ui);
    app.run();
}

struct AppState {
    config: Config,
    cached_dict_cfg: Option<DictionaryConfig>,
    cached_pipeline: Vec<Box<dyn Model>>,
}

impl AppState {
    fn new(config: Config) -> Self {
        Self {
            config,
            cached_dict_cfg: None,
            cached_pipeline: Vec::new(),
        }
    }

    fn dict_config(&self) -> DictionaryConfig {
        match self.config.model.get("dictionary") {
            Some(ModelConfig::Dictionary(d)) => d.clone(),
            _ => DictionaryConfig::default(),
        }
    }

    fn dict_config_mut(&mut self) -> &mut DictionaryConfig {
        let entry = self
            .config
            .model
            .entry("dictionary".to_string())
            .or_insert_with(|| ModelConfig::Dictionary(DictionaryConfig::default()));
        match entry {
            ModelConfig::Dictionary(d) => d,
            _ => {
                *entry = ModelConfig::Dictionary(DictionaryConfig::default());
                match entry {
                    ModelConfig::Dictionary(d) => d,
                    _ => unreachable!(),
                }
            }
        }
    }

    fn ensure_pipeline(&mut self) -> &[Box<dyn Model>] {
        let current = self.dict_config();
        if self.cached_dict_cfg.as_ref() != Some(&current) {
            let mem = if self.config.memory.enabled {
                Some(Arc::new(RwLock::new(UserMemory::load(
                    &config::user_memory_path(),
                    self.config.memory.clone(),
                ))))
            } else {
                None
            };
            self.cached_pipeline = models::build_pipeline_with_memory(&self.config, mem);
            self.cached_dict_cfg = Some(current);
        }
        &self.cached_pipeline
    }

    fn invalidate_pipeline(&mut self) {
        self.cached_dict_cfg = None;
    }
}

fn show_toast(window: &adw::PreferencesWindow, message: &str) {
    let toast = adw::Toast::builder()
        .title(message)
        .timeout(3)
        .build();
    window.add_toast(toast);
}

fn persist_and_reload(state: &AppState, window: &adw::PreferencesWindow) {
    if let Err(err) = config::save_config(&state.config, None) {
        show_toast(window, &format!("Ошибка сохранения: {err}"));
        return;
    }
    config::notify_daemon();
}

fn daemon_status_text() -> (String, bool, bool) {
    let paused = config::pause_path().exists();
    let pid = config::daemon_pid();
    let running = pid.is_some();
    let text = match pid {
        Some(pid) if paused => format!("Работает (PID {pid}), на паузе"),
        Some(pid) => format!("Работает (PID {pid})"),
        None if paused => "Остановлен, на паузе".to_string(),
        None => "Остановлен".to_string(),
    };
    (text, paused, running)
}

fn stop_daemon() -> anyhow::Result<()> {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "tinytc"])
        .status();
    if let Some(pid) = config::daemon_pid() {
        // SAFETY: sending SIGTERM to a verified live PID owned by the user.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    Ok(())
}

fn start_daemon() -> anyhow::Result<()> {
    let systemd_ok = Command::new("systemctl")
        .args(["--user", "start", "tinytc"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if systemd_ok {
        return Ok(());
    }
    Command::new("tinytc")
        .arg("run")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn sync_power_button(btn: &gtk::Button, running: bool) {
    if running {
        btn.set_label("Отключить");
        btn.remove_css_class("suggested-action");
        btn.add_css_class("destructive-action");
    } else {
        btn.set_label("Запустить");
        btn.remove_css_class("destructive-action");
        btn.add_css_class("suggested-action");
    }
}

fn sync_log_record_button(btn: &gtk::Button, row: &adw::ActionRow, recording: bool) {
    if recording {
        btn.set_label("Остановить запись");
        btn.remove_css_class("suggested-action");
        btn.add_css_class("destructive-action");
        row.set_subtitle(&format!("Идёт запись в {}", config::debug_log_path().display()));
    } else {
        btn.set_label("Начать запись");
        btn.remove_css_class("destructive-action");
        btn.add_css_class("suggested-action");
        row.set_subtitle("Записывает события клавиш, раскладки и исправлений в файл");
    }
}

fn run_cmd_output(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
                (false, true) => stdout.trim().to_string(),
                (true, false) => format!("[stderr] {}", stderr.trim()),
                (false, false) => format!("{}\n[stderr] {}", stdout.trim(), stderr.trim()),
                (true, true) => "(пусто)".to_string(),
            };
            if out.status.success() {
                combined
            } else {
                format!("[exit {}] {combined}", out.status)
            }
        }
        Err(err) => format!("(недоступно: {err})"),
    }
}

fn collect_diagnostics_report(cfg: &Config) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(8192);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let (status_text, paused, running) = daemon_status_text();

    let _ = writeln!(out, "=== TinyTypeCorrect Diagnostics ===");
    let _ = writeln!(out, "version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "timestamp_unix: {}.{:03}", now.as_secs(), now.subsec_millis());
    let _ = writeln!(out, "daemon: {status_text} (running={running}, paused={paused})");
    let _ = writeln!(
        out,
        "config_path: {}",
        config::read_config_path(None)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "built-in defaults".into())
    );
    let _ = writeln!(out, "debug_log_path: {}", config::debug_log_path().display());

    let _ = writeln!(out, "\n=== Environment ===");
    for var in [
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "WAYLAND_DISPLAY",
        "DISPLAY",
    ] {
        let val = std::env::var(var).unwrap_or_else(|_| "(unset)".into());
        let _ = writeln!(out, "{var}={val}");
    }
    let dbus_state = if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
        "set"
    } else {
        "unset"
    };
    let _ = writeln!(out, "DBUS_SESSION_BUS_ADDRESS={dbus_state}");

    let _ = writeln!(out, "\n=== System ===");
    let _ = writeln!(out, "$ uname -a\n{}", run_cmd_output("uname", &["-a"]));
    let _ = writeln!(out, "\n$ id\n{}", run_cmd_output("id", &[]));
    let _ = writeln!(out, "\n$ localectl status\n{}", run_cmd_output("localectl", &["status"]));
    let _ = writeln!(out, "\n$ setxkbmap -query\n{}", run_cmd_output("setxkbmap", &["-query"]));
    let _ = writeln!(
        out,
        "\n$ gsettings get org.gnome.desktop.input-sources sources\n{}",
        run_cmd_output("gsettings", &["get", "org.gnome.desktop.input-sources", "sources"])
    );
    let _ = writeln!(
        out,
        "\n$ qdbus org.kde.keyboard /Layouts getLayoutsList\n{}",
        run_cmd_output("qdbus", &["org.kde.keyboard", "/Layouts", "getLayoutsList"])
    );
    let _ = writeln!(
        out,
        "\n$ qdbus org.kde.keyboard /Layouts getLayout\n{}",
        run_cmd_output("qdbus", &["org.kde.keyboard", "/Layouts", "getLayout"])
    );

    let _ = writeln!(out, "\n=== Detected Keyboards ===");
    let keyboards = input::list_keyboards();
    if keyboards.is_empty() {
        let _ = writeln!(out, "(none)");
    } else {
        for (path, name) in keyboards {
            let _ = writeln!(out, "- {} ({})", name, path.display());
        }
    }

    let _ = writeln!(out, "\n=== Effective Config ===");
    match toml::to_string_pretty(cfg) {
        Ok(text) => out.push_str(&text),
        Err(err) => {
            let _ = writeln!(out, "(serialize failed: {err})");
        }
    }

    let _ = writeln!(out, "\n=== Debug Log File ===");
    let log_path = config::debug_log_path();
    match fs::read_to_string(&log_path) {
        Ok(text) if !text.is_empty() => {
            out.push_str(&text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        Ok(_) => {
            let _ = writeln!(out, "(empty)");
        }
        Err(_) => {
            let _ = writeln!(out, "(file not created yet)");
        }
    }

    let _ = writeln!(out, "\n=== Recent journalctl (tinytc) ===");
    let _ = writeln!(
        out,
        "{}",
        run_cmd_output("journalctl", &["--user", "-u", "tinytc", "-n", "200", "--no-pager"])
    );
    out
}

fn memory_stats_text(cfg: &Config) -> String {
    let path = config::user_memory_path();
    let mem = UserMemory::load(&path, cfg.memory.clone());
    let s = mem.stats();
    format!(
        "Слов: {} · Биграмм: {} · Защищено: {} · Шагов: {}",
        s.words, s.bigrams, s.protected_words, s.step
    )
}

fn build_ui(app: &adw::Application) {
    let initial_cfg = Config::load(None).unwrap_or_default();
    let state = Rc::new(RefCell::new(AppState::new(initial_cfg)));

    let window = adw::PreferencesWindow::builder()
        .application(app)
        .title("TinyTypeCorrect")
        .default_width(680)
        .default_height(640)
        .search_enabled(true)
        .build();

    let general_page = build_general_page(&state, &window);
    let dict_page = build_dictionary_page(&state, &window);
    let memory_page = build_memory_page(&state, &window);
    let dictation_page = build_dictation_page(&state, &window);
    let keyboard_page = build_keyboard_page(&state, &window);

    window.add(&general_page);
    window.add(&dict_page);
    window.add(&memory_page);
    window.add(&dictation_page);
    window.add(&keyboard_page);

    window.present();
}

// ---------------------------------------------------------------------------
// Page 1: Основное
// ---------------------------------------------------------------------------

fn build_general_page(
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Основное")
        .icon_name("preferences-system-symbolic")
        .build();

    // Group: Служба
    let service_group = adw::PreferencesGroup::builder()
        .title("Служба")
        .build();

    let (status_str, is_paused, is_running) = daemon_status_text();
    let status_row = adw::ActionRow::builder()
        .title("Состояние демона")
        .subtitle(&status_str)
        .build();
    let pause_btn = gtk::Button::builder()
        .label(if is_paused { "Возобновить" } else { "Пауза" })
        .valign(gtk::Align::Center)
        .sensitive(is_running)
        .build();
    {
        let status_row = status_row.clone();
        let pause_btn_ref = pause_btn.clone();
        let window = window.clone();
        pause_btn.connect_clicked(move |_| {
            let path = config::pause_path();
            let result = if path.exists() {
                fs::remove_file(&path)
            } else {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::write(&path, "")
            };
            if let Err(err) = result {
                show_toast(&window, &format!("Ошибка переключения паузы: {err}"));
                return;
            }
            let (text, paused, running) = daemon_status_text();
            status_row.set_subtitle(&text);
            pause_btn_ref.set_label(if paused { "Возобновить" } else { "Пауза" });
            pause_btn_ref.set_sensitive(running);
        });
    }
    status_row.add_suffix(&pause_btn);
    service_group.add(&status_row);

    let power_row = adw::ActionRow::builder()
        .title("Полное отключение")
        .subtitle("Останавливает демон, автозамену, смену раскладки и диктовку")
        .build();
    let power_btn = gtk::Button::builder()
        .valign(gtk::Align::Center)
        .build();
    sync_power_button(&power_btn, is_running);
    {
        let status_row = status_row.clone();
        let pause_btn_ref = pause_btn.clone();
        let power_btn_ref = power_btn.clone();
        let window = window.clone();
        power_btn.connect_clicked(move |_| {
            let (_, _, currently_running) = daemon_status_text();
            let res = if currently_running {
                stop_daemon()
            } else {
                start_daemon()
            };
            match res {
                Ok(()) => {
                    show_toast(
                        &window,
                        if currently_running {
                            "TinyTypeCorrect полностью отключён"
                        } else {
                            "TinyTypeCorrect запущен"
                        },
                    );
                }
                Err(err) => {
                    show_toast(&window, &format!("Ошибка управления службой: {err}"));
                }
            }
            let status_row = status_row.clone();
            let pause_btn_ref = pause_btn_ref.clone();
            let power_btn_ref = power_btn_ref.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
                let (text, paused, running) = daemon_status_text();
                status_row.set_subtitle(&text);
                pause_btn_ref.set_label(if paused { "Возобновить" } else { "Пауза" });
                pause_btn_ref.set_sensitive(running);
                sync_power_button(&power_btn_ref, running);
            });
        });
    }
    power_row.add_suffix(&power_btn);
    service_group.add(&power_row);

    let cfg = state.borrow().config.clone();

    service_group.add(&make_switch_row(
        "Включить автозамену",
        None,
        cfg.general.enabled,
        state,
        window,
        |s, v| s.config.general.enabled = v,
    ));
    service_group.add(&make_switch_row(
        "Мгновенная замена при пробеле",
        Some("Исправляет слово до отпускания клавиши"),
        cfg.correction.instant_replace,
        state,
        window,
        |s, v| s.config.correction.instant_replace = v,
    ));
    service_group.add(&make_switch_row(
        "Уважать ручную отмену",
        Some("Не исправляет повторно слово после отката"),
        cfg.correction.respect_retyping,
        state,
        window,
        |s, v| s.config.correction.respect_retyping = v,
    ));
    service_group.add(&make_switch_row(
        "Сохранять регистр",
        None,
        cfg.correction.preserve_case,
        state,
        window,
        |s, v| s.config.correction.preserve_case = v,
    ));
    page.add(&service_group);

    // Group: Исправления
    let fix_group = adw::PreferencesGroup::builder()
        .title("Исправления")
        .build();

    fix_group.add(&make_switch_row(
        "Убирать случайные пробелы",
        Some("при вет → привет"),
        cfg.correction.merge_words,
        state,
        window,
        |s, v| s.config.correction.merge_words = v,
    ));
    fix_group.add(&make_switch_row(
        "Пробел после знаков препинания",
        Some("привет,мир → привет, мир"),
        cfg.correction.fix_punctuation_spacing,
        state,
        window,
        |s, v| s.config.correction.fix_punctuation_spacing = v,
    ));
    fix_group.add(&make_switch_row(
        "Исправлять двойной Shift",
        Some("ПРивет → Привет"),
        cfg.correction.fix_double_caps,
        state,
        window,
        |s, v| s.config.correction.fix_double_caps = v,
    ));
    fix_group.add(&make_switch_row(
        "Исправлять Caps Lock + Shift",
        Some("пРИВЕТ → Привет"),
        cfg.correction.fix_inverted_caps,
        state,
        window,
        |s, v| s.config.correction.fix_inverted_caps = v,
    ));
    fix_group.add(&make_switch_row(
        "Исправлять неправильную раскладку",
        Some("ghbdtn → привет, руддщ → hello"),
        cfg.correction.fix_layout,
        state,
        window,
        |s, v| s.config.correction.fix_layout = v,
    ));
    page.add(&fix_group);

    // Group: Проверка
    let test_group = adw::PreferencesGroup::builder()
        .title("Проверка")
        .description("Живой тест текущих параметров")
        .build();

    let word_entry = adw::EntryRow::builder()
        .title("Слово для проверки")
        .build();
    let ctx_entry = adw::EntryRow::builder()
        .title("Контекст (необязательно)")
        .build();
    let result_row = adw::ActionRow::builder()
        .title("Результат")
        .subtitle("Введите слово выше")
        .build();

    let update_preview = {
        let state = Rc::clone(state);
        let word_entry = word_entry.clone();
        let ctx_entry = ctx_entry.clone();
        let result_row = result_row.clone();
        Rc::new(move || {
            let word = word_entry.text().to_string();
            let word = word.trim();
            if word.is_empty() {
                result_row.set_subtitle("Введите слово выше");
                return;
            }
            let context = ctx_entry.text().to_string();
            let mut st = state.borrow_mut();
            let corr_cfg = st.config.correction.clone();
            let models = st.ensure_pipeline();
            let merged = if corr_cfg.merge_words {
                context
                    .split_whitespace()
                    .next_back()
                    .and_then(|prev| engine::try_merge(models, &corr_cfg, prev, word, &context))
            } else {
                None
            };
            let result = merged.or_else(|| engine::correct(models, &corr_cfg, word, &context));
            match result {
                Some(c) => {
                    result_row.set_subtitle(&format!("{} → {} ({})", c.original, c.corrected, c.model));
                }
                None => result_row.set_subtitle("Без изменений"),
            }
        })
    };

    {
        let f = Rc::clone(&update_preview);
        word_entry.connect_changed(move |_| f());
    }
    {
        let f = Rc::clone(&update_preview);
        ctx_entry.connect_changed(move |_| f());
    }

    test_group.add(&word_entry);
    test_group.add(&ctx_entry);
    test_group.add(&result_row);
    page.add(&test_group);

    // Group: Диагностика и логи
    let diag_group = adw::PreferencesGroup::builder()
        .title("Диагностика и логи")
        .description("Включите запись, воспроизведите проблему, затем скопируйте или сохраните отчёт")
        .build();

    let record_row = adw::ActionRow::builder()
        .title("Запись отладочных логов")
        .build();
    let record_btn = gtk::Button::builder()
        .valign(gtk::Align::Center)
        .build();
    sync_log_record_button(&record_btn, &record_row, cfg.general.log_to_file);
    {
        let state = Rc::clone(state);
        let window = window.clone();
        let record_row_ref = record_row.clone();
        let record_btn_ref = record_btn.clone();
        record_btn.connect_clicked(move |_| {
            let start = !state.borrow().config.general.log_to_file;
            if start {
                let path = config::debug_log_path();
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let banner = format!(
                    "=== tinytc debug log started (v{}) ===\n",
                    env!("CARGO_PKG_VERSION")
                );
                if let Err(err) = fs::write(&path, banner) {
                    show_toast(&window, &format!("Ошибка создания файла лога: {err}"));
                    return;
                }
            }
            {
                let mut st = state.borrow_mut();
                st.config.general.log_to_file = start;
                st.config.general.log_level = if start { "debug" } else { "info" }.to_string();
                persist_and_reload(&st, &window);
            }
            sync_log_record_button(&record_btn_ref, &record_row_ref, start);
            show_toast(
                &window,
                if start {
                    "Запись логов включена"
                } else {
                    "Запись логов остановлена"
                },
            );
        });
    }
    record_row.add_suffix(&record_btn);
    diag_group.add(&record_row);

    let export_row = adw::ActionRow::builder()
        .title("Извлечь логи")
        .subtitle("Собрать отчёт (система, раскладки, конфиг и логи) для отправки")
        .build();
    let export_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk::Align::Center)
        .build();
    let copy_btn = gtk::Button::builder()
        .label("Копировать")
        .valign(gtk::Align::Center)
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        copy_btn.connect_clicked(move |_| {
            let report = collect_diagnostics_report(&state.borrow().config);
            window.clipboard().set_text(&report);
            show_toast(&window, "Диагностические логи скопированы");
        });
    }
    let save_btn = gtk::Button::builder()
        .label("Сохранить…")
        .valign(gtk::Align::Center)
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        save_btn.connect_clicked(move |_| {
            let report = collect_diagnostics_report(&state.borrow().config);
            let dialog = gtk::FileDialog::builder()
                .title("Сохранить диагностические логи")
                .initial_name("tinytc-diagnostics.log")
                .build();
            let window_ref = window.clone();
            dialog.save(Some(&window), gio::Cancellable::NONE, move |res| {
                let Ok(file) = res else {
                    return;
                };
                let Some(path) = file.path() else {
                    show_toast(&window_ref, "Не удалось получить путь для сохранения");
                    return;
                };
                match fs::write(&path, report.as_bytes()) {
                    Ok(()) => show_toast(&window_ref, "Логи сохранены"),
                    Err(err) => show_toast(&window_ref, &format!("Ошибка сохранения: {err}")),
                }
            });
        });
    }
    export_box.append(&copy_btn);
    export_box.append(&save_btn);
    export_row.add_suffix(&export_box);
    diag_group.add(&export_row);
    page.add(&diag_group);

    page
}

// ---------------------------------------------------------------------------
// Page 2: Словарь
// ---------------------------------------------------------------------------

fn build_dictionary_page(
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Словарь")
        .icon_name("accessories-dictionary-symbolic")
        .build();

    let dcfg = state.borrow().dict_config();
    let corr_cfg = state.borrow().config.correction.clone();

    // Group: Язык и декодер
    let lang_group = adw::PreferencesGroup::builder()
        .title("Язык и декодер")
        .build();

    lang_group.add(&make_switch_row(
        "Только русский язык",
        Some("Не трогает английские слова"),
        dcfg.russian_only,
        state,
        window,
        |s, v| {
            s.dict_config_mut().russian_only = v;
            s.invalidate_pipeline();
        },
    ));
    lang_group.add(&make_switch_row(
        "Русская морфология",
        Some("Учитывает словоформы из встроенного словаря"),
        dcfg.morphology,
        state,
        window,
        |s, v| {
            s.dict_config_mut().morphology = v;
            s.invalidate_pipeline();
        },
    ));
    lang_group.add(&make_switch_row(
        "Разделять слитные слова",
        Some("какдела → как дела"),
        dcfg.split_words,
        state,
        window,
        |s, v| {
            s.dict_config_mut().split_words = v;
            s.invalidate_pipeline();
        },
    ));
    lang_group.add(&make_switch_row(
        "Совместный декодер фраз",
        Some("Ищет пробелы и опечатки вместе"),
        dcfg.phrase_decoder,
        state,
        window,
        |s, v| {
            s.dict_config_mut().phrase_decoder = v;
            s.invalidate_pipeline();
        },
    ));
    lang_group.add(&make_switch_row(
        "Учитывать контекст",
        None,
        dcfg.use_context,
        state,
        window,
        |s, v| {
            s.dict_config_mut().use_context = v;
            s.invalidate_pipeline();
        },
    ));
    lang_group.add(&make_switch_row(
        "Подставлять пропущенные буквы",
        None,
        dcfg.missing_letters,
        state,
        window,
        |s, v| {
            s.dict_config_mut().missing_letters = v;
            s.invalidate_pipeline();
        },
    ));
    page.add(&lang_group);

    // Group: Параметры поиска
    let search_group = adw::PreferencesGroup::builder()
        .title("Параметры поиска")
        .build();

    search_group.add(&make_spin_row(
        "Максимум правок",
        None,
        dcfg.max_distance as f64,
        0.0,
        2.0,
        1.0,
        0,
        state,
        window,
        |s, v| {
            s.dict_config_mut().max_distance = v.round() as usize;
            s.invalidate_pipeline();
        },
    ));
    search_group.add(&make_spin_row(
        "Порог уверенности",
        Some("Выше — осторожнее замены"),
        dcfg.min_margin,
        0.0,
        2.0,
        0.05,
        2,
        state,
        window,
        |s, v| {
            s.dict_config_mut().min_margin = v;
            s.invalidate_pipeline();
        },
    ));
    search_group.add(&make_spin_row(
        "Слов в контексте",
        None,
        corr_cfg.context_words as f64,
        0.0,
        12.0,
        1.0,
        0,
        state,
        window,
        |s, v| {
            s.config.correction.context_words = v.round() as usize;
        },
    ));
    page.add(&search_group);

    // Group: Свой словарь
    let user_group = adw::PreferencesGroup::builder()
        .title("Свой словарь")
        .description("Слова из этого списка никогда не исправляются")
        .build();

    let add_entry = adw::EntryRow::builder()
        .title("Добавить слово")
        .show_apply_button(true)
        .build();
    user_group.add(&add_entry);

    let list_box = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .margin_top(12)
        .build();
    user_group.add(&list_box);

    let refresh_words: Rc<RefCell<Option<Rc<dyn Fn()>>>> = Rc::new(RefCell::new(None));
    let rebuild: Rc<dyn Fn()> = {
        let list_box = list_box.clone();
        let state = Rc::clone(state);
        let window = window.clone();
        let refresh_words = Rc::clone(&refresh_words);
        Rc::new(move || {
            while let Some(child) = list_box.first_child() {
                list_box.remove(&child);
            }
            let words = config::load_user_words();
            if words.is_empty() {
                let empty = adw::ActionRow::builder()
                    .title("Нет добавленных слов")
                    .css_classes(["dim-label"])
                    .build();
                list_box.append(&empty);
                return;
            }
            for word in words {
                let row = adw::ActionRow::builder()
                    .title(&word)
                    .build();
                let del_btn = gtk::Button::builder()
                    .icon_name("edit-delete-symbolic")
                    .valign(gtk::Align::Center)
                    .tooltip_text("Удалить")
                    .css_classes(["flat"])
                    .build();
                let word_to_del = word.clone();
                let state = Rc::clone(&state);
                let window = window.clone();
                let refresh_words = Rc::clone(&refresh_words);
                del_btn.connect_clicked(move |_| {
                    let mut all = config::load_user_words();
                    all.retain(|w| w != &word_to_del);
                    if let Err(err) = config::save_user_words(&all) {
                        show_toast(&window, &format!("Ошибка удаления: {err}"));
                        return;
                    }
                    state.borrow_mut().invalidate_pipeline();
                    config::notify_daemon();
                    show_toast(&window, &format!("Удалено: {word_to_del}"));
                    if let Some(cb) = refresh_words.borrow().as_ref() {
                        cb();
                    }
                });
                row.add_suffix(&del_btn);
                list_box.append(&row);
            }
        })
    };
    *refresh_words.borrow_mut() = Some(Rc::clone(&rebuild));
    rebuild();

    {
        let add_entry_ref = add_entry.clone();
        let state = Rc::clone(state);
        let window = window.clone();
        let rebuild = Rc::clone(&rebuild);
        add_entry.connect_apply(move |_| {
            let new_word = add_entry_ref.text().trim().to_string();
            if new_word.is_empty() {
                return;
            }
            let mut all = config::load_user_words();
            if !all.iter().any(|w| w.eq_ignore_ascii_case(&new_word)) {
                all.push(new_word.clone());
                all.sort();
                if let Err(err) = config::save_user_words(&all) {
                    show_toast(&window, &format!("Ошибка сохранения: {err}"));
                    return;
                }
                state.borrow_mut().invalidate_pipeline();
                config::notify_daemon();
                show_toast(&window, &format!("Добавлено: {new_word}"));
            }
            add_entry_ref.set_text("");
            rebuild();
        });
    }

    page.add(&user_group);
    page
}

// ---------------------------------------------------------------------------
// Page 3: Память
// ---------------------------------------------------------------------------

fn build_memory_page(
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Память")
        .icon_name("document-open-recent-symbolic")
        .build();

    let mcfg = state.borrow().config.memory.clone();

    let learn_group = adw::PreferencesGroup::builder()
        .title("Адаптивное обучение")
        .build();

    learn_group.add(&make_switch_row(
        "Адаптивная память",
        Some("Учится на отменах и личных словосочетаниях"),
        mcfg.enabled,
        state,
        window,
        |s, v| {
            s.config.memory.enabled = v;
            s.invalidate_pipeline();
        },
    ));
    learn_group.add(&make_spin_row(
        "Порог запоминания отмен",
        Some("После скольких отмен слово защищается постоянно"),
        mcfg.learn_threshold,
        1.0,
        10.0,
        0.5,
        1,
        state,
        window,
        |s, v| {
            s.config.memory.learn_threshold = v;
            s.invalidate_pipeline();
        },
    ));
    learn_group.add(&make_spin_row(
        "Период забывания (дней)",
        None,
        mcfg.half_life_days,
        1.0,
        365.0,
        1.0,
        0,
        state,
        window,
        |s, v| {
            s.config.memory.half_life_days = v;
            s.invalidate_pipeline();
        },
    ));
    learn_group.add(&make_spin_row(
        "Период забывания (слов)",
        None,
        mcfg.half_life_steps,
        500.0,
        50000.0,
        500.0,
        0,
        state,
        window,
        |s, v| {
            s.config.memory.half_life_steps = v;
            s.invalidate_pipeline();
        },
    ));
    page.add(&learn_group);

    let data_group = adw::PreferencesGroup::builder()
        .title("Данные памяти")
        .build();

    let stats_row = adw::ActionRow::builder()
        .title("Статистика")
        .subtitle(&memory_stats_text(&state.borrow().config))
        .build();
    let refresh_btn = gtk::Button::builder()
        .label("Обновить")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    {
        let state = Rc::clone(state);
        let stats_row = stats_row.clone();
        refresh_btn.connect_clicked(move |_| {
            stats_row.set_subtitle(&memory_stats_text(&state.borrow().config));
        });
    }
    stats_row.add_suffix(&refresh_btn);
    data_group.add(&stats_row);

    let forget_entry = adw::EntryRow::builder()
        .title("Забыть слово")
        .show_apply_button(true)
        .build();
    {
        let forget_ref = forget_entry.clone();
        let state = Rc::clone(state);
        let stats_row = stats_row.clone();
        let window = window.clone();
        forget_entry.connect_apply(move |_| {
            let word = forget_ref.text().trim().to_string();
            if word.is_empty() {
                return;
            }
            let path = config::user_memory_path();
            let cfg = state.borrow().config.clone();
            let mut mem = UserMemory::load(&path, cfg.memory.clone());
            if mem.forget(&word) {
                if let Err(err) = mem.save_atomic(&path) {
                    show_toast(&window, &format!("Ошибка сохранения: {err}"));
                } else {
                    state.borrow_mut().invalidate_pipeline();
                    config::notify_daemon();
                    show_toast(&window, &format!("Забыто: {word}"));
                }
            } else {
                show_toast(&window, &format!("«{word}» не найдено в памяти"));
            }
            forget_ref.set_text("");
            stats_row.set_subtitle(&memory_stats_text(&cfg));
        });
    }
    data_group.add(&forget_entry);

    let reset_row = adw::ActionRow::builder()
        .title("Сбросить память")
        .subtitle("Удалит накопленные отмены и биграммы")
        .build();
    let reset_btn = gtk::Button::builder()
        .label("Сбросить")
        .valign(gtk::Align::Center)
        .css_classes(["destructive-action"])
        .build();
    {
        let state = Rc::clone(state);
        let stats_row = stats_row.clone();
        let window = window.clone();
        reset_btn.connect_clicked(move |_| {
            let dialog = adw::AlertDialog::new(
                Some("Сбросить адаптивную память?"),
                Some("Накопленные отмены, личные слова и биграммы будут удалены."),
            );
            dialog.add_response("cancel", "Отмена");
            dialog.add_response("reset", "Сбросить");
            dialog.set_response_appearance("reset", adw::ResponseAppearance::Destructive);
            dialog.set_default_response(Some("cancel"));
            dialog.set_close_response("cancel");
            let state = Rc::clone(&state);
            let stats_row = stats_row.clone();
            let window_ref = window.clone();
            dialog.connect_response(None, move |_, response| {
                if response != "reset" {
                    return;
                }
                let path = config::user_memory_path();
                let cfg = state.borrow().config.clone();
                let mut mem = UserMemory::load(&path, cfg.memory.clone());
                mem.reset();
                if let Err(err) = mem.save_atomic(&path) {
                    show_toast(&window_ref, &format!("Ошибка сброса: {err}"));
                } else {
                    state.borrow_mut().invalidate_pipeline();
                    config::notify_daemon();
                    stats_row.set_subtitle(&memory_stats_text(&cfg));
                    show_toast(&window_ref, "Адаптивная память сброшена");
                }
            });
            dialog.present(Some(&window));
        });
    }
    reset_row.add_suffix(&reset_btn);
    data_group.add(&reset_row);

    page.add(&data_group);
    page
}

// ---------------------------------------------------------------------------
// Page 4: Диктовка
// ---------------------------------------------------------------------------

fn dictation_models_summary(cfg: &Config) -> String {
    let paths = dictation::model_paths(&cfg.dictation);
    let fmt = |p: &std::path::Path| match fs::metadata(p) {
        Ok(m) if m.len() > 0 => format!("{:.1} МБ", m.len() as f64 / 1_048_576.0),
        _ => "нет".to_string(),
    };
    format!(
        "ASR ({}): {} · VAD: {} · LID: {}",
        cfg.dictation.model_pack,
        fmt(&paths.asr),
        fmt(&paths.vad),
        fmt(&paths.lid)
    )
}

fn format_hotkey_display(keys: &[String]) -> String {
    if keys.is_empty() {
        return "Не задана".to_string();
    }
    keys.iter()
        .map(|k| k.strip_prefix("KEY_").unwrap_or(k))
        .collect::<Vec<_>>()
        .join(" + ")
}

fn gdk_key_to_evdev_name(key: gdk::Key) -> Option<&'static str> {
    match key {
        gdk::Key::Alt_R | gdk::Key::ISO_Level3_Shift => Some("KEY_RIGHTALT"),
        gdk::Key::Alt_L => Some("KEY_LEFTALT"),
        gdk::Key::Control_L => Some("KEY_LEFTCTRL"),
        gdk::Key::Control_R => Some("KEY_RIGHTCTRL"),
        gdk::Key::Shift_L => Some("KEY_LEFTSHIFT"),
        gdk::Key::Shift_R => Some("KEY_RIGHTSHIFT"),
        gdk::Key::Super_L | gdk::Key::Meta_L => Some("KEY_LEFTMETA"),
        gdk::Key::Super_R | gdk::Key::Meta_R => Some("KEY_RIGHTMETA"),
        gdk::Key::space => Some("KEY_SPACE"),
        gdk::Key::Caps_Lock => Some("KEY_CAPSLOCK"),
        gdk::Key::Scroll_Lock => Some("KEY_SCROLLLOCK"),
        gdk::Key::Pause => Some("KEY_PAUSE"),
        gdk::Key::Insert => Some("KEY_INSERT"),
        gdk::Key::Tab => Some("KEY_TAB"),
        gdk::Key::grave => Some("KEY_GRAVE"),
        gdk::Key::Menu => Some("KEY_COMPOSE"),
        gdk::Key::F1 => Some("KEY_F1"),
        gdk::Key::F2 => Some("KEY_F2"),
        gdk::Key::F3 => Some("KEY_F3"),
        gdk::Key::F4 => Some("KEY_F4"),
        gdk::Key::F5 => Some("KEY_F5"),
        gdk::Key::F6 => Some("KEY_F6"),
        gdk::Key::F7 => Some("KEY_F7"),
        gdk::Key::F8 => Some("KEY_F8"),
        gdk::Key::F9 => Some("KEY_F9"),
        gdk::Key::F10 => Some("KEY_F10"),
        gdk::Key::F11 => Some("KEY_F11"),
        gdk::Key::F12 => Some("KEY_F12"),
        _ => {
            if let Some(c) = key.to_unicode() {
                let upper = c.to_ascii_uppercase();
                return match upper {
                    'A' => Some("KEY_A"),
                    'B' => Some("KEY_B"),
                    'C' => Some("KEY_C"),
                    'D' => Some("KEY_D"),
                    'E' => Some("KEY_E"),
                    'F' => Some("KEY_F"),
                    'G' => Some("KEY_G"),
                    'H' => Some("KEY_H"),
                    'I' => Some("KEY_I"),
                    'J' => Some("KEY_J"),
                    'K' => Some("KEY_K"),
                    'L' => Some("KEY_L"),
                    'M' => Some("KEY_M"),
                    'N' => Some("KEY_N"),
                    'O' => Some("KEY_O"),
                    'P' => Some("KEY_P"),
                    'Q' => Some("KEY_Q"),
                    'R' => Some("KEY_R"),
                    'S' => Some("KEY_S"),
                    'T' => Some("KEY_T"),
                    'U' => Some("KEY_U"),
                    'V' => Some("KEY_V"),
                    'W' => Some("KEY_W"),
                    'X' => Some("KEY_X"),
                    'Y' => Some("KEY_Y"),
                    'Z' => Some("KEY_Z"),
                    _ => None,
                };
            }
            None
        }
    }
}

fn build_dictation_page(
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Диктовка")
        .icon_name("audio-input-microphone-symbolic")
        .build();

    let dcfg = state.borrow().config.dictation.clone();

    let ctrl_group = adw::PreferencesGroup::builder()
        .title("Управление")
        .build();

    ctrl_group.add(&make_switch_row(
        "Включить голосовую диктовку",
        Some("Офлайн-распознавание речи через TinyASR"),
        dcfg.enabled,
        state,
        window,
        |s, v| s.config.dictation.enabled = v,
    ));

    let mode_model = gtk::StringList::new(&["При удержании", "По нажатию"]);
    let mode_row = adw::ComboRow::builder()
        .title("Режим активации")
        .model(&mode_model)
        .selected(match dcfg.mode {
            DictationMode::Hold => 0,
            DictationMode::Toggle => 1,
        })
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        mode_row.connect_selected_notify(move |r| {
            let mut st = state.borrow_mut();
            st.config.dictation.mode = if r.selected() == 1 {
                DictationMode::Toggle
            } else {
                DictationMode::Hold
            };
            persist_and_reload(&st, &window);
        });
    }
    ctrl_group.add(&mode_row);

    let hotkey_row = adw::ActionRow::builder()
        .title("Комбинация клавиш")
        .subtitle(&format_hotkey_display(&dcfg.hotkey))
        .build();
    let capture_btn = gtk::Button::builder()
        .label("Задать")
        .valign(gtk::Align::Center)
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        let hotkey_row = hotkey_row.clone();
        let capture_btn_ref = capture_btn.clone();
        let capturing = Rc::new(RefCell::new(false));
        let captured: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

        let key_ctrl = gtk::EventControllerKey::new();
        {
            let state = Rc::clone(&state);
            let capturing = Rc::clone(&capturing);
            let captured = Rc::clone(&captured);
            let hotkey_row = hotkey_row.clone();
            let capture_btn_ref = capture_btn_ref.clone();
            key_ctrl.connect_key_pressed(move |_, key, _, _| {
                if !*capturing.borrow() {
                    return glib::Propagation::Proceed;
                }
                if key == gdk::Key::Escape {
                    *capturing.borrow_mut() = false;
                    captured.borrow_mut().clear();
                    capture_btn_ref.set_label("Задать");
                    hotkey_row.set_subtitle(&format_hotkey_display(
                        &state.borrow().config.dictation.hotkey,
                    ));
                    return glib::Propagation::Stop;
                }
                if let Some(name) = gdk_key_to_evdev_name(key) {
                    let mut list = captured.borrow_mut();
                    if !list.iter().any(|k| k == name) {
                        list.push(name.to_string());
                    }
                    hotkey_row.set_subtitle(&format_hotkey_display(&list));
                }
                glib::Propagation::Stop
            });
        }
        {
            let state = Rc::clone(&state);
            let window = window.clone();
            let capturing = Rc::clone(&capturing);
            let captured = Rc::clone(&captured);
            let hotkey_row = hotkey_row.clone();
            let capture_btn_ref = capture_btn_ref.clone();
            key_ctrl.connect_key_released(move |_, _, _, _| {
                if !*capturing.borrow() {
                    return;
                }
                let list = captured.borrow().clone();
                if list.is_empty() {
                    return;
                }
                *capturing.borrow_mut() = false;
                captured.borrow_mut().clear();
                capture_btn_ref.set_label("Задать");
                hotkey_row.set_subtitle(&format_hotkey_display(&list));
                let mut st = state.borrow_mut();
                st.config.dictation.hotkey = list;
                persist_and_reload(&st, &window);
            });
        }
        window.add_controller(key_ctrl);

        let hotkey_row_click = hotkey_row.clone();
        let capture_btn_click = capture_btn_ref.clone();
        capture_btn.connect_clicked(move |_| {
            let mut active = capturing.borrow_mut();
            *active = !*active;
            captured.borrow_mut().clear();
            if *active {
                capture_btn_click.set_label("Отмена");
                hotkey_row_click.set_subtitle("Нажмите клавишу или сочетание…");
            } else {
                capture_btn_click.set_label("Задать");
            }
        });
    }
    hotkey_row.add_suffix(&capture_btn);
    ctrl_group.add(&hotkey_row);

    let lang_model = gtk::StringList::new(&["Авто (RU/EN/UK)", "Русский", "Английский", "Украинский"]);
    let lang_codes = ["auto", "ru", "en", "uk"];
    let lang_idx = lang_codes
        .iter()
        .position(|c| *c == dcfg.language.as_str())
        .unwrap_or(0) as u32;
    let lang_row = adw::ComboRow::builder()
        .title("Язык распознавания")
        .model(&lang_model)
        .selected(lang_idx)
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        lang_row.connect_selected_notify(move |r| {
            let idx = (r.selected() as usize).min(lang_codes.len() - 1);
            let mut st = state.borrow_mut();
            st.config.dictation.language = lang_codes[idx].to_string();
            persist_and_reload(&st, &window);
        });
    }
    ctrl_group.add(&lang_row);

    ctrl_group.add(&make_spin_row(
        "Потоков CPU",
        None,
        dcfg.threads as f64,
        1.0,
        8.0,
        1.0,
        0,
        state,
        window,
        |s, v| s.config.dictation.threads = v.round() as usize,
    ));
    ctrl_group.add(&make_switch_row(
        "Добавлять пробел в конце",
        None,
        dcfg.trailing_space,
        state,
        window,
        |s, v| s.config.dictation.trailing_space = v,
    ));
    ctrl_group.add(&make_switch_row(
        "Стриминг промежуточного текста",
        Some("Печатает текст по ходу речи и уточняет после завершения"),
        dcfg.streaming,
        state,
        window,
        |s, v| s.config.dictation.streaming = v,
    ));
    page.add(&ctrl_group);

    let model_group = adw::PreferencesGroup::builder()
        .title("Модель TinyASR")
        .build();

    let model_status_row = adw::ActionRow::builder()
        .title("Файлы модели")
        .subtitle(&dictation_models_summary(&state.borrow().config))
        .build();
    let dl_btn = gtk::Button::builder()
        .label(if dictation::models_ready(&dcfg) {
            "Проверить"
        } else {
            "Скачать модели"
        })
        .valign(gtk::Align::Center)
        .build();
    {
        let state = Rc::clone(state);
        let window = window.clone();
        let model_status_row = model_status_row.clone();
        let dl_btn_ref = dl_btn.clone();
        dl_btn.connect_clicked(move |_| {
            let cfg_copy = state.borrow().config.dictation.clone();
            dl_btn_ref.set_sensitive(false);
            dl_btn_ref.set_label("Загрузка…");
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let res = dictation::download_models(&cfg_copy).map_err(|e| e.to_string());
                let _ = tx.send(res);
            });
            let state = Rc::clone(&state);
            let window = window.clone();
            let model_status_row = model_status_row.clone();
            let dl_btn_ref = dl_btn_ref.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
                match rx.try_recv() {
                    Ok(Ok(())) => {
                        model_status_row
                            .set_subtitle(&dictation_models_summary(&state.borrow().config));
                        dl_btn_ref.set_sensitive(true);
                        dl_btn_ref.set_label("Проверить");
                        show_toast(&window, "Модели TinyASR готовы");
                        glib::ControlFlow::Break
                    }
                    Ok(Err(err)) => {
                        dl_btn_ref.set_sensitive(true);
                        dl_btn_ref.set_label("Скачать модели");
                        show_toast(&window, &format!("Ошибка загрузки: {err}"));
                        glib::ControlFlow::Break
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        dl_btn_ref.set_sensitive(true);
                        dl_btn_ref.set_label("Скачать модели");
                        glib::ControlFlow::Break
                    }
                }
            });
        });
    }
    model_status_row.add_suffix(&dl_btn);
    model_group.add(&model_status_row);
    page.add(&model_group);

    page
}

// ---------------------------------------------------------------------------
// Page 5: Клавиатура
// ---------------------------------------------------------------------------

fn build_keyboard_page(
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Клавиатура")
        .icon_name("input-keyboard-symbolic")
        .build();

    let cfg = state.borrow().config.clone();

    let input_group = adw::PreferencesGroup::builder()
        .title("Ввод и диагностика")
        .build();

    input_group.add(&make_spin_row(
        "Задержка ввода (мс)",
        Some("Увеличьте до 1–2, если приложение пропускает буквы"),
        cfg.correction.typing_delay_ms as f64,
        0.0,
        20.0,
        1.0,
        0,
        state,
        window,
        |s, v| s.config.correction.typing_delay_ms = v.round() as u64,
    ));
    input_group.add(&make_spin_row(
        "Минимальная длина слова",
        None,
        cfg.correction.min_word_len as f64,
        2.0,
        10.0,
        1.0,
        0,
        state,
        window,
        |s, v| s.config.correction.min_word_len = v.round() as usize,
    ));
    input_group.add(&make_spin_row(
        "Интервал сканирования устройств (сек)",
        None,
        cfg.general.device_rescan_secs as f64,
        1.0,
        30.0,
        1.0,
        0,
        state,
        window,
        |s, v| s.config.general.device_rescan_secs = v.round() as u64,
    ));
    input_group.add(&make_switch_row(
        "Логировать задержки",
        Some("Пишет время стадий в journald без текста"),
        cfg.correction.trace_latency,
        state,
        window,
        |s, v| s.config.correction.trace_latency = v,
    ));
    page.add(&input_group);

    let dev_group = adw::PreferencesGroup::builder()
        .title("Обнаруженные клавиатуры")
        .build();

    let keyboards = input::list_keyboards();
    if keyboards.is_empty() {
        let empty = adw::ActionRow::builder()
            .title("Клавиатуры не обнаружены")
            .subtitle("Проверьте, что пользователь состоит в группе input")
            .build();
        dev_group.add(&empty);
    } else {
        for (path, name) in keyboards {
            let row = adw::ActionRow::builder()
                .title(&name)
                .subtitle(&path.display().to_string())
                .build();
            dev_group.add(&row);
        }
    }
    page.add(&dev_group);

    page
}

// ---------------------------------------------------------------------------
// Row helpers
// ---------------------------------------------------------------------------

fn make_switch_row<F>(
    title: &str,
    subtitle: Option<&str>,
    initial: bool,
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
    apply: F,
) -> adw::SwitchRow
where
    F: Fn(&mut AppState, bool) + 'static,
{
    let mut builder = adw::SwitchRow::builder().title(title).active(initial);
    if let Some(sub) = subtitle {
        builder = builder.subtitle(sub);
    }
    let row = builder.build();
    let state = Rc::clone(state);
    let window = window.clone();
    row.connect_active_notify(move |r| {
        let mut st = state.borrow_mut();
        apply(&mut st, r.is_active());
        persist_and_reload(&st, &window);
    });
    row
}

#[allow(clippy::too_many_arguments)]
fn make_spin_row<F>(
    title: &str,
    subtitle: Option<&str>,
    initial: f64,
    min: f64,
    max: f64,
    step: f64,
    digits: u32,
    state: &Rc<RefCell<AppState>>,
    window: &adw::PreferencesWindow,
    apply: F,
) -> adw::SpinRow
where
    F: Fn(&mut AppState, f64) + 'static,
{
    let row = adw::SpinRow::with_range(min, max, step);
    row.set_title(title);
    if let Some(sub) = subtitle {
        row.set_subtitle(sub);
    }
    row.set_digits(digits);
    row.set_value(initial);
    let state = Rc::clone(state);
    let window = window.clone();
    row.connect_value_notify(move |r| {
        let mut st = state.borrow_mut();
        apply(&mut st, r.value());
        persist_and_reload(&st, &window);
    });
    row
}
