use eframe::egui::{self, RichText};

use super::remote::Outgoing;
use super::widgets::{self, glyph};
use super::{shown, pick_folder, theme, App, FolderTarget, Frame};
use crate::ipc::Command;
use crate::daemon::shell;
use crate::util;

fn joined(parts: &[String]) -> String {
    parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("  ·  ")
}

fn mbit(kbps: f64) -> String {
    tf!("{:.1} Мбит/с", "{:.1} Mbps", kbps / 1000.0)
}

pub fn show(app: &mut App, ui: &mut egui::Ui, frame: &Frame<'_>) {
    widgets::page_header(ui, t!("Сервис", "Service"), t!("Диагностика", "Diagnostics"), t!("Оборудование, кодировщики и подробные счётчики: сколько ресурсов уходит на запись прямо сейчас.", "Hardware, encoders and detailed counters: how many resources recording uses right now."));
    ui.horizontal(|ui| {
        if widgets::ghost_button(ui, glyph::REFRESH, t!("Обновить сведения", "Refresh")).clicked() {
            app.remote.send(Outgoing::RefreshDevices);
        }
        if widgets::ghost_button(ui, glyph::FOLDER, t!("Журналы", "Logs")).clicked() {
            shell::open_path(&util::log_dir().display().to_string());
        }
        if widgets::ghost_button(ui, glyph::FOLDER, t!("Папка настроек", "Settings folder")).clicked() {
            shell::open_path(&util::app_data_dir().display().to_string());
        }
        if frame.devices_loading {
            ui.spinner();
        }
    });
    ui.add_space(18.0);
    if let Some(status) = frame.status {
        let e = &status.engine;
        super::updates::card(app, ui, status);
        widgets::gap(ui);
        cache_card(app, ui, e);
        widgets::gap(ui);
        let p = &e.process;
        widgets::card(ui, |ui| {
            widgets::section(ui, t!("Процесс", "Process"), t!("Фоновая служба Kage Replay: захват, кодирование и буфер", "Kage Replay background service: capture, encoding and buffer"));
            ui.columns(4, |cols| {
                widgets::stat(&mut cols[0], t!("CPU сейчас", "CPU now"), format!("{:.2} %", p.cpu_now), theme::INK);
                widgets::stat(&mut cols[1], t!("CPU в среднем", "CPU average"), format!("{:.2} %", p.cpu_avg), theme::INK);
                widgets::stat(&mut cols[2], t!("CPU максимум", "CPU peak"), format!("{:.2} %", p.cpu_peak), if p.cpu_peak > 10.0 { theme::AMBER } else { theme::INK });
                widgets::stat(&mut cols[3], t!("Память", "Memory"), util::format_bytes(p.working_set), theme::INK);
            });
            ui.add_space(14.0);
            widgets::key_value(
                ui,
                t!("Загрузка CPU", "CPU usage"),
                joined(&[
                    tf!("{:.2} % сейчас", "{:.2} % now", p.cpu_now),
                    tf!("в среднем {:.2} %", "average {:.2} %", p.cpu_avg),
                    tf!("макс {:.2} %", "max {:.2} %", p.cpu_peak),
                    tf!("{:.3} ядра из {}", "{:.3} cores of {}", p.cpu_cores, p.logical_cpus),
                ]),
            );
            widgets::key_value(ui, t!("Время CPU", "CPU time"), joined(&[tf!("пользователь {:.1} с", "user {:.1} s", p.user_sec), tf!("ядро системы {:.1} с", "system kernel {:.1} s", p.kernel_sec)]));
            widgets::key_value(
                ui,
                t!("Память", "Memory"),
                joined(&[
                    tf!("рабочий набор {}", "working set {}", util::format_bytes(p.working_set)),
                    tf!("пик {}", "peak {}", util::format_bytes(p.peak_working_set)),
                    tf!("выделено {}", "committed {}", util::format_bytes(p.private_bytes)),
                ]),
            );
            widgets::key_value(ui, t!("Запись на диск", "Disk writes"), joined(&[tf!("{}/с", "{}/s", util::format_bytes(p.disk_write_bps as u64)), tf!("всего {}", "total {}", util::format_bytes(p.disk_written))]));
            widgets::key_value(ui, t!("Потоки и дескрипторы", "Threads and handles"), tf!("{} потоков  ·  {} дескрипторов", "{} threads  ·  {} handles", p.threads, p.handles));
            widgets::key_value(ui, t!("Служба работает", "Service uptime"), util::format_duration(p.running_sec));
            widgets::key_value(ui, t!("Сессия захвата", "Capture session"), if e.session_active { util::format_duration(e.uptime_sec) } else { t!("не активна", "inactive").into() });
            widgets::key_value(
                ui,
                t!("Буфер", "Buffer"),
                joined(&[
                    tf!("{} из {}", "{} of {}", util::format_duration(e.buffered_seconds), util::format_duration(e.buffer_target_sec as f64)),
                    util::format_bytes(e.buffer_bytes),
                    if e.buffer_on_disk { t!("на диске", "on disk").into() } else { t!("в памяти", "in memory").into() },
                ]),
            );
            if let Some(game) = &e.game_detected {
                widgets::key_value(ui, t!("Обнаруженная игра", "Detected game"), game.clone());
            }
        });
        widgets::gap(ui);
        for v in &e.video {
            widgets::card(ui, |ui| {
                widgets::section(ui, &tf!("Конвейер: {}", "Pipeline: {}", shown(&v.info.source)), &shown(&v.info.status));
                ui.columns(4, |cols| {
                    widgets::stat(&mut cols[0], t!("Уникальные к/с", "Unique fps"), format!("{:.1}", v.unique_fps), theme::INK);
                    widgets::stat(&mut cols[1], t!("В файл к/с", "To file fps"), format!("{:.1}", v.output_fps), theme::INK);
                    let target = if v.info.target_kbps > 0 { format!("{} / {}", mbit(v.bitrate_kbps), mbit(v.info.target_kbps as f64)) } else { mbit(v.bitrate_kbps) };
                    widgets::stat(&mut cols[2], t!("Битрейт / цель", "Bitrate / target"), target, theme::INK);
                    widgets::stat(&mut cols[3], t!("GPU на кадр", "GPU per frame"), tf!("{:.2} мс", "{:.2} ms", v.render_ms), theme::INK);
                });
                ui.add_space(14.0);
                widgets::key_value(ui, t!("Метод захвата", "Capture method"), v.info.backend.clone());
                widgets::key_value(ui, t!("Видеокарта", "Graphics card"), v.info.adapter.clone());
                widgets::key_value(ui, t!("Кодировщик", "Encoder"), joined(&[v.info.encoder.clone(), v.info.rate_control.clone(), if v.info.gop > 0 { format!("GOP {}", v.info.gop) } else { String::new() }]));
                widgets::key_value(ui, t!("Разрешение", "Resolution"), tf!("{}×{} → {}×{} @ {:.3} к/с", "{}×{} → {}×{} @ {:.3} fps", v.info.source_width, v.info.source_height, v.info.width, v.info.height, v.info.fps));
                widgets::key_value(
                    ui,
                    t!("Кадры в секунду", "Frames per second"),
                    joined(&[
                        tf!("с источника {:.1}", "from source {:.1}", v.capture_fps),
                        tf!("уникальных {:.1}", "unique {:.1}", v.unique_fps),
                        tf!("повторов {:.1}", "repeated {:.1}", v.duplicate_fps),
                        tf!("пропусков {:.1}", "dropped {:.1}", v.drop_fps),
                        tf!("закодировано {:.1}", "encoded {:.1}", v.encode_fps),
                    ]),
                );
                widgets::key_value(
                    ui,
                    t!("Всего кадров", "Total frames"),
                    joined(&[
                        tf!("в файл {}", "to file {}", v.total_emitted),
                        tf!("повторов {}", "repeated {}", v.total_duplicated),
                        tf!("пропущено {} (кодировщик занят {}, задержка потока {})", "dropped {} (encoder busy {}, thread delay {})", v.total_dropped, v.starved_total, v.late_total),
                    ]),
                );
                if let Some(err) = &v.info.error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).color(theme::RED));
                }
            });
            widgets::gap(ui);
        }
        if !e.audio.is_empty() {
            app.wants_levels();
            widgets::card(ui, |ui| {
                widgets::section(ui, t!("Звук", "Audio"), &tf!("{} дорож. в файле", "tracks in file: {}", e.audio_tracks));
                for source in &e.audio {
                    let meter = frame.meters.get(&shown(&source.name)).copied().unwrap_or_default();
                    let db = |v: f32| if v > -59.5 { tf!("{v:.1} дБ", "{v:.1} dB") } else { t!("тишина", "silence").to_string() };
                    widgets::key_value(ui, &shown(&source.name), joined(&[shown(&source.status), tf!("уровень {}", "level {}", db(meter.level_db())), tf!("пик {}", "peak {}", db(meter.peak_db()))]));
                }
            });
            widgets::gap(ui);
        }
        if !status.hotkey_errors.is_empty() {
            widgets::card(ui, |ui| {
                widgets::section(ui, t!("Горячие клавиши", "Hotkeys"), "");
                for err in &status.hotkey_errors {
                    ui.label(RichText::new(err).color(theme::AMBER));
                }
            });
            widgets::gap(ui);
        }
    }
    let Some(devices) = frame.devices else { return };
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Система", "System"), "");
        widgets::key_value(ui, t!("Сборка Windows", "Windows build"), devices.os_build.to_string());
        widgets::key_value(ui, "Windows Graphics Capture", if devices.graphics_capture { t!("поддерживается", "supported") } else { t!("недоступен", "unavailable") });
        widgets::key_value(ui, t!("Захват звука приложений", "App audio capture"), if devices.os_build >= 20348 { t!("поддерживается", "supported") } else { t!("требуется Windows 11", "requires Windows 11") });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Мониторы", "Monitors"), "");
        for m in &devices.monitors {
            widgets::key_value(
                ui,
                &m.name,
                tf!("{}×{}  ·  {:.3} Гц ({}/{})  ·  {}{}", "{}×{}  ·  {:.3} Hz ({}/{})  ·  {}{}", m.width, m.height, m.refresh_hz(), m.refresh_num, m.refresh_den, m.adapter_name, if m.primary { t!("  ·  основной", "  ·  primary") } else { "" }),
            );
        }
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Видеокодировщики", "Video encoders"), t!("Найдены через Media Foundation для видеокарты основного монитора", "Found through Media Foundation for the primary monitor's graphics card"));
        if devices.encoders.is_empty() {
            ui.label(RichText::new(t!("Кодировщики не найдены. Установите драйвер видеокарты или Media Feature Pack для Windows N.", "No encoders found. Install the graphics driver, or the Media Feature Pack on Windows N.")).color(theme::AMBER));
        }
        for enc in &devices.encoders {
            ui.horizontal(|ui| {
                widgets::chip(ui, enc.codec.short(), if enc.hardware { theme::GOOD } else { theme::INK_2 });
                ui.label(&enc.name);
                ui.label(widgets::faint(if enc.hardware { t!("аппаратный", "hardware") } else { t!("программный", "software") }));
            });
            ui.add_space(4.0);
        }
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Аудиоустройства", "Audio devices"), "");
        for d in &devices.outputs {
            widgets::key_value(ui, if d.is_default { t!("Вывод, по умолчанию", "Output, default") } else { t!("Вывод", "Output") }, d.name.clone());
        }
        for d in &devices.inputs {
            widgets::key_value(ui, if d.is_default { t!("Ввод, по умолчанию", "Input, default") } else { t!("Ввод", "Input") }, d.name.clone());
        }
    });
}

fn cache_card(app: &mut App, ui: &mut egui::Ui, e: &crate::engine::EngineStatus) {
    let confirm_id = egui::Id::new("kage_confirm_clear_cache");
    let mut confirm = ui.data(|d| d.get_temp::<bool>(confirm_id)).unwrap_or(false);
    let mut pick = false;
    let mut clear = false;
    let applied_dir = e.cache_dir.clone();
    let Some(draft) = app.draft.as_mut() else { return };
    let pending_dir = draft.general.cache_dir().display().to_string();
    let g = &mut draft.general;
    let limit = g.max_cache_gb as u64 * 1024 * 1024 * 1024;
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Кеш", "Cache"), t!("Дисковый буфер повторов и тестовые записи микрофона. Файлы временные и удаляются сами", "Disk replay buffer and microphone test recordings. These files are temporary and delete themselves"));
        widgets::framed(ui, 14.0, theme::white(6), Some(theme::LINE), egui::Margin::symmetric(14.0, 10.0), |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(widgets::icon(glyph::FOLDER, 15.0).color(theme::ACCENT));
                ui.add(egui::Label::new(widgets::medium(&applied_dir, 14.0).color(theme::INK)).truncate());
            });
            if !applied_dir.eq_ignore_ascii_case(&pending_dir) {
                ui.label(RichText::new(tf!("После применения: {pending_dir}", "After applying: {pending_dir}")).size(12.5).color(theme::AMBER));
            }
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(widgets::tracked(&util::format_bytes(e.cache_bytes), egui::FontId::new(22.0, theme::bold()), theme::INK, -0.4));
            ui.label(widgets::faint(tf!("из {} ГБ", "of {} GB", g.max_cache_gb)));
        });
        ui.add_space(6.0);
        widgets::progress(ui, (e.cache_bytes as f64 / limit.max(1) as f64) as f32, theme::INK, 6.0);
        ui.add_space(12.0);
        widgets::setting_row(ui, t!("Максимальный размер кеша", "Maximum cache size"), t!("Если дисковый буфер упрётся в предел, самые старые секунды удаляются", "If the disk buffer hits the limit, the oldest seconds are deleted"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut g.max_cache_gb, 1..=500).logarithmic(true).suffix(t!(" ГБ", " GB")));
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if widgets::ghost_button(ui, glyph::FOLDER, t!("Изменить папку", "Change folder")).clicked() {
                pick = true;
            }
            if widgets::ghost_button(ui, glyph::OPEN, t!("Открыть", "Open")).clicked() {
                let _ = std::fs::create_dir_all(&applied_dir);
                shell::open_path(&applied_dir);
            }
            if confirm {
                if widgets::button_sm(ui, widgets::Tone::Danger, glyph::DELETE, t!("Да, очистить", "Yes, clear"), true).clicked() {
                    clear = true;
                    confirm = false;
                }
                if widgets::button_sm(ui, widgets::Tone::Ghost, "", t!("Отмена", "Cancel"), true).clicked() {
                    confirm = false;
                }
                ui.label(widgets::faint(t!("Буфер повторов начнётся заново", "The replay buffer will start over")));
            } else if widgets::button_sm(ui, widgets::Tone::Ghost, glyph::BROOM, t!("Очистить кеш", "Clear cache"), true).clicked() {
                confirm = true;
            }
        });
    });
    ui.data_mut(|d| d.insert_temp(confirm_id, confirm));
    if pick {
        app.folder_pick = Some((FolderTarget::DiskBuffer, pick_folder()));
    }
    if clear {
        app.remote.command(Command::ClearCache);
        app.flash(t!("Кеш очищен", "Cache cleared"), false);
    }
}
