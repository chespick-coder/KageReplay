use eframe::egui::{self, vec2, Align, Layout, RichText};

use super::remote::Outgoing;
use super::widgets::{self, glyph, SegStyle, Tone};
use super::{pick_folder, theme, App, FolderTarget, Frame};
use crate::config::*;
use crate::i18n::Language;
use crate::ipc::Command;
use crate::util;

fn profile_bar(app: &mut App, ui: &mut egui::Ui) {
    let Some(draft) = app.draft.as_ref() else { return };
    let names: Vec<(usize, String)> = draft.profiles.iter().enumerate().map(|(i, p)| (i, p.name.clone())).collect();
    let active = draft.active_profile;
    widgets::framed(ui, 22.0, theme::PANEL, Some(theme::LINE), egui::Margin { left: 18.0, right: 8.0, top: 6.0, bottom: 6.0 }, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(widgets::icon(glyph::PROFILE, 14.0).color(theme::INK_2));
                ui.label(widgets::medium(t!("Профиль", "Profile"), 14.0));
                let mut editing = app.editing.min(names.len().saturating_sub(1));
                let options: Vec<(usize, String)> = names
                    .iter()
                    .map(|(i, n)| (*i, if *i == active { tf!("{n}  · активный", "{n}  · active") } else { n.clone() }))
                    .collect();
                let font = egui::FontId::new(14.0, theme::medium());
                let widest = options.iter().map(|(_, label)| ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), theme::INK).size().x)).fold(0.0, f32::max);
                let width = (widest + 56.0).clamp(220.0, 420.0).ceil();
                if widgets::combo(ui, "profile_bar", &mut editing, &options, width) {
                    app.editing = editing;
                }
                if app.editing != active {
                    ui.label(widgets::faint(t!("изменения вступят в силу, когда профиль станет активным", "changes take effect when the profile becomes active")));
                }
            });
        });
    ui.add_space(18.0);
}

fn profile(app: &mut App) -> Option<&mut Profile> {
    let editing = app.editing;
    app.draft.as_mut().and_then(|d| d.profiles.get_mut(editing))
}

fn codec_available(frame: &Frame<'_>, codec: Codec) -> Option<bool> {
    let devices = frame.devices?;
    Some(devices.encoders.iter().any(|e| e.codec == codec && e.hardware) || (codec == Codec::H264 && devices.encoders.iter().any(|e| e.codec == codec)))
}

fn estimate_mb_per_minute(video: &VideoSettings, audio: &AudioSettings) -> f64 {
    let kbps = match video.rate_control {
        RateControl::Cbr => video.bitrate_kbps as f64,
        RateControl::Vbr => video.bitrate_kbps as f64 * 0.85,
        RateControl::Quality => video.max_bitrate_kbps as f64 * 0.6,
    };
    let lanes = video.sources.len().max(1) as f64;
    let audio_kbps = audio.bitrate_kbps as f64 * audio.track_count() as f64;
    (kbps * lanes + audio_kbps) * 60.0 / 8.0 / 1024.0
}

fn start_tune(video: VideoSettings, ctx: egui::Context) -> crossbeam_channel::Receiver<Result<(VideoSettings, String), String>> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    if crate::util::sandboxed() {
        let _ = tx.send(Ok((video, "test".into())));
        return rx;
    }
    std::thread::spawn(move || {
        let result = crate::ipc::Client::connect(std::time::Duration::from_secs(2))
            .map_err(|e| e.to_string())
            .and_then(|mut client| client.request(&crate::ipc::Request::Tune(Box::new(video))).map_err(|e| e.to_string()))
            .and_then(|response| match response {
                crate::ipc::Response::Tuned(video, report) => Ok((*video, report)),
                crate::ipc::Response::Error(err) => Err(err),
                _ => Err(t!("служба ответила неожиданно", "unexpected response from the service").to_string()),
            });
        let _ = tx.send(result);
        ctx.request_repaint();
    });
    rx
}

pub fn video(app: &mut App, ui: &mut egui::Ui, frame: &Frame<'_>) {
    widgets::page_header(ui, t!("Настройки", "Settings"), t!("Видео", "Video"), t!("Источники, кодек, частота кадров и качество изображения.", "Sources, codec, frame rate and picture quality."));
    profile_bar(app, ui);
    let devices = frame.devices.cloned();
    let mut refresh = false;
    let mut flash: Option<(String, bool)> = None;
    let tuned = app.tune_job.as_ref().and_then(|rx| rx.try_recv().ok());
    if tuned.is_some() {
        app.tune_job = None;
    }
    let tuning = app.tune_job.is_some();
    if tuning {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(200));
    }
    let mut start_tuning = None;
    let backup_folder = app.draft.as_ref().map(|d| d.general.backup_dir()).and_then(|dir| dir.file_name().map(|n| n.to_string_lossy().to_string())).unwrap_or_default();
    {
        let Some(profile) = profile(app) else { return };
        match tuned {
            Some(Ok((video, report))) => {
                let v = &mut profile.video;
                v.codec = video.codec;
                v.encoder = video.encoder;
                v.fps = video.fps;
                v.resolution = video.resolution;
                v.rate_control = video.rate_control;
                v.bitrate_kbps = video.bitrate_kbps;
                v.max_bitrate_kbps = video.max_bitrate_kbps;
                v.speed_quality = video.speed_quality;
                v.keyframe_interval_sec = video.keyframe_interval_sec;
                flash = Some((tf!("Подобрано: {report}", "Picked: {report}"), false));
            }
            Some(Err(err)) => flash = Some((tf!("Не удалось подобрать: {err}", "Could not pick settings: {err}"), true)),
            None => {}
        }
        let audio_settings = profile.audio.clone();
        let buffer_sec = profile.replay.duration_sec as f64;
        let backup = &mut profile.recording.mp4_backup;
        let v = &mut profile.video;

        widgets::card(ui, |ui| {
            widgets::section_with_action(ui, t!("Источники", "Sources"), t!("Каждый источник записывается в отдельный файл с общими звуковыми дорожками", "Each source is recorded to its own file with shared audio tracks"), |ui| {
                if widgets::ghost_button(ui, glyph::REFRESH, t!("Обновить", "Refresh")).clicked() {
                    refresh = true;
                }
            });
            let mut remove = None;
            for (i, source) in v.sources.iter().enumerate() {
                ui.horizontal(|ui| {
                    let icon = match source {
                        VideoSource::Monitor { .. } => glyph::MONITOR,
                        VideoSource::Window { .. } => glyph::WINDOW,
                    };
                    ui.label(widgets::icon(icon, 16.0).color(theme::INK_2));
                    let mut label = source.display_name();
                    if let (VideoSource::Monitor { id, .. }, Some(d)) = (source, &devices) {
                        let found = if id == "primary" { d.monitors.iter().find(|m| m.primary) } else { d.monitors.iter().find(|m| &m.id == id) };
                        match found {
                            Some(m) => label = tf!("{} · {}×{} @ {:.2} Гц", "{} · {}×{} @ {:.2} Hz", if id == "primary" { t!("Основной монитор", "Primary monitor").to_string() } else { m.name.clone() }, m.width, m.height, m.refresh_hz()),
                            None => label.push_str(t!(" · не подключён, будет использован основной", " · not connected, the primary one will be used")),
                        }
                    }
                    ui.label(widgets::medium(label, 14.5));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if v.sources.len() > 1 && widgets::icon_button(ui, glyph::DELETE, t!("Убрать источник", "Remove source")).clicked() {
                            remove = Some(i);
                        }
                    });
                });
            }
            if let Some(i) = remove {
                v.sources.remove(i);
            }
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(d) = &devices {
                    ui.menu_button(RichText::new(tf!("{}  Добавить монитор", "{}  Add monitor", glyph::ADD)).family(theme::icons()), |ui| {
                        let primary = VideoSource::Monitor { id: "primary".into(), name: t!("Основной монитор", "Primary monitor").into() };
                        if !v.sources.contains(&primary) && ui.button(t!("Основной монитор (следовать за основным)", "Primary monitor (follow the primary)")).clicked() {
                            v.sources.push(primary);
                            ui.close_menu();
                        }
                        for m in &d.monitors {
                            let source = VideoSource::Monitor { id: m.id.clone(), name: m.name.clone() };
                            let exists = v.sources.iter().any(|s| matches!(s, VideoSource::Monitor { id, .. } if id == &m.id));
                            if !exists && ui.button(m.label()).clicked() {
                                v.sources.push(source);
                                ui.close_menu();
                            }
                        }
                    });
                    ui.menu_button(RichText::new(tf!("{}  Добавить окно", "{}  Add window", glyph::ADD)).family(theme::icons()), |ui| {
                        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                            for w in &d.windows {
                                let text = format!("{} - {}", w.exe, w.title.chars().take(60).collect::<String>());
                                if ui.button(text).clicked() {
                                    v.sources.push(VideoSource::Window { exe: w.exe.clone(), title: w.title.clone() });
                                    ui.close_menu();
                                }
                            }
                        });
                    });
                    if ui.button(t!("Заменить на основной монитор", "Replace with the primary monitor")).clicked() {
                        v.sources = vec![VideoSource::Monitor { id: "primary".into(), name: t!("Основной монитор", "Primary monitor").into() }];
                    }
                } else {
                    ui.spinner();
                    ui.label(widgets::faint(t!("Загружаем список мониторов и окон…", "Loading the list of monitors and windows…")));
                }
            });
            ui.add_space(4.0);
            ui.label(widgets::faint(t!("Окно захватывается через Windows Graphics Capture и подключается автоматически, когда приложение запускается.", "The window is captured through Windows Graphics Capture and attaches automatically when the app starts.")));
        });
        widgets::gap(ui);

        widgets::card(ui, |ui| {
            widgets::section_with_action(ui, t!("Кодирование", "Encoding"), t!("NVIDIA NVENC напрямую, AMD AMF и Intel Quick Sync через Media Foundation - без копирования кадров в память", "NVIDIA NVENC directly, AMD AMF and Intel Quick Sync through Media Foundation - without copying frames to system memory"), |ui| {
                if tuning {
                    ui.spinner();
                    ui.label(widgets::faint(t!("Проверяем кодировщик, до 20 секунд…", "Testing the encoder, up to 20 seconds…")));
                } else if widgets::ghost_button(ui, glyph::BOLT, t!("Подобрать автоматически", "Pick automatically")).on_hover_text(t!("Короткий тест кодировщика: сначала ровные кадры без пропусков, затем максимум качества", "A short encoder test: first steady frames with no drops, then maximum quality")).clicked() {
                    start_tuning = Some(v.clone());
                }
            });
            let codec_options: Vec<(Codec, String)> = Codec::ALL
                .iter()
                .map(|&c| {
                    let suffix = match codec_available(frame, c) {
                        Some(true) => "",
                        Some(false) => t!(" - нет на этой видеокарте", " - not available on this graphics card"),
                        None => "",
                    };
                    let note = match c {
                        Codec::H264 => t!(" · максимальная совместимость", " · maximum compatibility"),
                        Codec::Hevc => t!(" · лучше качество при том же размере", " · better quality at the same size"),
                        Codec::Av1 => t!(" · самый эффективный, RTX 40+/RX 7000+/Arc", " · the most efficient, RTX 40+/RX 7000+/Arc"),
                    };
                    (c, format!("{}{}{}", c.label(), note, suffix))
                })
                .collect();
            widgets::setting_row(ui, t!("Кодек", "Codec"), t!("H.264 откроется где угодно; HEVC и AV1 дают меньший размер файла", "H.264 opens anywhere; HEVC and AV1 give smaller files"), |ui| {
                widgets::combo(ui, "codec", &mut v.codec, &codec_options, 380.0);
            });
            if codec_available(frame, v.codec) == Some(false) {
                ui.label(RichText::new(t!("Этот кодек не поддерживается видеокартой - запись не запустится. Выберите H.264.", "The graphics card does not support this codec - recording will not start. Choose H.264.")).color(theme::AMBER));
                ui.add_space(6.0);
            }
            widgets::setting_row(
                ui,
                t!("Контейнер файла", "File container"),
                match v.container {
                    Container::Mp4 => t!("MP4: открывается везде, в том числе в Telegram, Discord и на телефонах", "MP4: opens everywhere, including Telegram, Discord and phones"),
                    Container::Mkv => t!("MKV: файл не повреждается, даже если запись оборвалась. Telegram и iPhone его не воспроизводят", "MKV: the file survives even if the recording is cut off. Telegram and iPhone cannot play it"),
                    Container::Mov => t!("MOV: для Premiere, DaVinci и Final Cut. AV1 в MOV поддерживают не все программы", "MOV: for Premiere, DaVinci and Final Cut. Not every program supports AV1 in MOV"),
                },
                |ui| {
                    let options: Vec<(Container, String)> = Container::ALL.iter().map(|c| (*c, c.label().to_string())).collect();
                    widgets::segmented(ui, "container", &mut v.container, &options, SegStyle::Solid);
                },
            );
            if v.container != Container::Mp4 {
                widgets::setting_row(ui, t!("Запасной вариант в MP4", "MP4 backup copy"), &tf!("Каждый повтор и запись дополнительно сохраняются в MP4 в папку «{}». Файлы займут вдвое больше места", "Every replay and recording is also saved as MP4 in the “{}” folder. Files will take twice as much space", backup_folder), |ui| {
                    widgets::toggle(ui, backup);
                });
            }
            widgets::setting_row(ui, t!("Кодировщик", "Encoder"), t!("Авто выбирает аппаратный, а при его отсутствии - программный H.264", "Auto picks a hardware encoder, or software H.264 if there is none"), |ui| {
                widgets::combo(
                    ui,
                    "encoder_pref",
                    &mut v.encoder,
                    &[
                        (EncoderPreference::Auto, t!("Автоматически", "Automatic").into()),
                        (EncoderPreference::Hardware, t!("Только аппаратный", "Hardware only").into()),
                        (EncoderPreference::Software, t!("Программный (нагружает CPU)", "Software (loads the CPU)").into()),
                    ],
                    260.0,
                );
            });
            widgets::setting_row(ui, t!("Управление битрейтом", "Bitrate control"), t!("CBR держит битрейт ровно как задано. VBR берёт столько, сколько нужно сцене, но не больше пика", "CBR keeps the bitrate exactly as set. VBR takes as much as the scene needs, but no more than the peak"), |ui| {
                widgets::combo(
                    ui,
                    "rc",
                    &mut v.rate_control,
                    &[
                        (RateControl::Vbr, RateControl::Vbr.label().into()),
                        (RateControl::Cbr, RateControl::Cbr.label().into()),
                        (RateControl::Quality, RateControl::Quality.label().into()),
                    ],
                    260.0,
                );
            });
            match v.rate_control {
                RateControl::Quality => {
                    widgets::setting_row(ui, t!("Качество", "Quality"), t!("Чем выше, тем лучше картинка и больше файл", "Higher means a better picture and a larger file"), |ui| {
                        widgets::slider(ui, egui::Slider::new(&mut v.quality, 1..=100).suffix(" %"));
                    });
                    widgets::setting_row(ui, t!("Предел битрейта", "Bitrate limit"), t!("Ограничение для сложных сцен", "A cap for complex scenes"), |ui| {
                        let mut mbps = v.max_bitrate_kbps as f32 / 1000.0;
                        if widgets::slider(ui, egui::Slider::new(&mut mbps, 5.0..=200.0).suffix(t!(" Мбит/с", " Mbps")).max_decimals(0)).changed() {
                            v.max_bitrate_kbps = (mbps * 1000.0) as u32;
                        }
                    });
                }
                _ => {
                    widgets::setting_row(ui, t!("Битрейт", "Bitrate"), t!("Для 1080p60: 20-50 Мбит/с, для 1440p/4K или 120+ FPS - больше", "For 1080p60: 20-50 Mbps, more for 1440p/4K or 120+ FPS"), |ui| {
                        let mut mbps = v.bitrate_kbps as f32 / 1000.0;
                        if widgets::slider(ui, egui::Slider::new(&mut mbps, 2.0..=150.0).suffix(t!(" Мбит/с", " Mbps")).max_decimals(0)).changed() {
                            v.bitrate_kbps = (mbps * 1000.0) as u32;
                            v.max_bitrate_kbps = v.max_bitrate_kbps.max(v.bitrate_kbps);
                        }
                    });
                    if v.rate_control == RateControl::Vbr {
                        widgets::setting_row(ui, t!("Пиковый битрейт", "Peak bitrate"), t!("Сколько кодировщик может взять на динамичных сценах", "How much the encoder may use in fast scenes"), |ui| {
                            let mut mbps = v.max_bitrate_kbps as f32 / 1000.0;
                            let min = v.bitrate_kbps as f32 / 1000.0;
                            if widgets::slider(ui, egui::Slider::new(&mut mbps, min..=200.0).suffix(t!(" Мбит/с", " Mbps")).max_decimals(0)).changed() {
                                v.max_bitrate_kbps = (mbps * 1000.0) as u32;
                            }
                        });
                    }
                }
            }
            widgets::setting_row(ui, t!("Пресет: скорость ↔ качество", "Preset: speed ↔ quality"), t!("Левее - меньше нагрузка на видеокарту, правее - лучше детализация", "Left - less load on the graphics card, right - better detail"), |ui| {
                widgets::slider(ui, egui::Slider::new(&mut v.speed_quality, 0..=100));
            });
            widgets::setting_row(ui, t!("Интервал ключевых кадров", "Keyframe interval"), t!("Клип начинается с ключевого кадра: меньший интервал - точнее начало", "A clip starts at a keyframe: a shorter interval gives a more precise start"), |ui| {
                widgets::slider(ui, egui::Slider::new(&mut v.keyframe_interval_sec, 0.5..=5.0).suffix(t!(" с", " s")).step_by(0.5));
            });
        });
        widgets::gap(ui);

        widgets::card(ui, |ui| {
            widgets::section(ui, t!("Кадры и разрешение", "Frames and resolution"), t!("Kage Replay выдаёт ровно заданную частоту и честно показывает, сколько кадров уникальных", "Kage Replay outputs exactly the chosen frame rate and honestly shows how many frames are unique"));
            let refresh_hz = devices.as_ref().and_then(|d| d.monitors.iter().find(|m| m.primary).map(|m| m.refresh_hz()));
            let mut fps_options: Vec<(FpsMode, String)> = [30u32, 60, 90, 120, 144, 165, 240].iter().map(|f| (FpsMode::Fixed(*f), format!("{f}"))).collect();
            fps_options.push((
                FpsMode::MonitorRefresh,
                match refresh_hz {
                    Some(hz) => tf!("Монитор · {hz:.2} Гц", "Monitor · {hz:.2} Hz"),
                    None => t!("Как у монитора", "Match monitor").into(),
                },
            ));
            if !fps_options.iter().any(|(m, _)| *m == v.fps) {
                if let FpsMode::Fixed(f) = v.fps {
                    fps_options.insert(0, (v.fps, format!("{f}")));
                }
            }
            widgets::caps(ui, t!("Частота кадров", "Frame rate"));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                widgets::segmented(ui, "fps_mode", &mut v.fps, &fps_options, SegStyle::Solid);
                ui.add_space(6.0);
                if let FpsMode::Fixed(fps) = &mut v.fps {
                    ui.add(egui::DragValue::new(fps).range(1..=360).suffix(t!(" к/с", " fps")));
                }
            });
            ui.label(widgets::faint(t!("Режим «Как у монитора» использует точную частоту дисплея (например 143,98 Гц), поэтому кадры не теряются и не дублируются из-за расхождения таймингов.", "“Match monitor” uses the exact display refresh rate (143.98 Hz, for example), so frames are neither lost nor repeated because of timing drift.")));
            ui.add_space(10.0);
            ui.add_space(6.0);
            widgets::caps(ui, t!("Разрешение", "Resolution"));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let custom = matches!(v.resolution, ResolutionMode::Custom(..));
                let mut options = vec![
                    (ResolutionMode::Native, t!("Исходное", "Native").to_string()),
                    (ResolutionMode::Height(2160), "2160p".into()),
                    (ResolutionMode::Height(1440), "1440p".into()),
                    (ResolutionMode::Height(1080), "1080p".into()),
                    (ResolutionMode::Height(720), "720p".into()),
                ];
                options.push((if custom { v.resolution } else { ResolutionMode::Custom(1920, 1080) }, t!("Своё", "Custom").into()));
                widgets::segmented(ui, "resolution_mode", &mut v.resolution, &options, SegStyle::Solid);
                if let ResolutionMode::Custom(w, h) = &mut v.resolution {
                    ui.add_space(6.0);
                    ui.add(egui::DragValue::new(w).range(128..=7680));
                    ui.label("×");
                    ui.add(egui::DragValue::new(h).range(128..=4320));
                }
            });
            ui.label(widgets::faint(t!("Уменьшение выполняется на GPU фильтром с 16 выборками - мелкий текст остаётся читаемым.", "Downscaling runs on the GPU with a 16-sample filter - small text stays readable.")));
            ui.add_space(10.0);
            widgets::setting_row(ui, t!("Показывать курсор", "Show cursor"), "", |ui| {
                widgets::toggle(ui, &mut v.capture_cursor);
            });
            widgets::setting_row(ui, t!("Метод захвата экрана", "Screen capture method"), t!("Desktop Duplication - минимальная задержка для игр, Graphics Capture - совместимость", "Desktop Duplication - minimum latency for games, Graphics Capture - compatibility"), |ui| {
                widgets::combo(
                    ui,
                    "backend",
                    &mut v.backend,
                    &[
                        (CaptureBackend::Auto, CaptureBackend::Auto.label().into()),
                        (CaptureBackend::DesktopDuplication, CaptureBackend::DesktopDuplication.label().into()),
                        (CaptureBackend::GraphicsCapture, CaptureBackend::GraphicsCapture.label().into()),
                    ],
                    260.0,
                );
            });
        });
        widgets::gap(ui);
        let per_minute = estimate_mb_per_minute(v, &audio_settings);
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(widgets::icon(glyph::INFO, 16.0).color(theme::ACCENT));
                ui.label(tf!(
                    "Примерно {:.0} МБ на минуту видео · буфер {} займёт ≈ {:.0} МБ", "About {:.0} MB per minute of video · a {} buffer takes ≈ {:.0} MB",
                    per_minute,
                    util::format_duration(buffer_sec),
                    per_minute * buffer_sec / 60.0
                ));
            });
        });
    }

    if let Some(video) = start_tuning {
        app.tune_job = Some(start_tune(video, ui.ctx().clone()));
    }
    if refresh {
        app.remote.send(Outgoing::RefreshDevices);
    }
    if let Some((text, error)) = flash {
        app.flash(text, error);
    }
}


pub fn audio(app: &mut App, ui: &mut egui::Ui, frame: &Frame<'_>) {
    widgets::page_header(ui, t!("Настройки", "Settings"), t!("Звук", "Audio"), t!("Источники, фильтры микрофона, громкость и дорожки для монтажа.", "Sources, microphone filters, volume and tracks for editing."));
    profile_bar(app, ui);
    app.wants_levels();
    let devices = frame.devices.cloned();
    let mut refresh = false;
    let mut mic_test = app.mic_test.take();
    let cache_dir = app.draft.as_ref().map(|d| d.general.cache_dir()).unwrap_or_else(|| crate::util::default_disk_buffer_dir().join(".kage-buffer"));
    let Some(profile) = profile(app) else {
        app.mic_test = mic_test;
        return;
    };
    let a = &mut profile.audio;
    widgets::card(ui, |ui| {
        widgets::section_with_action(ui, t!("Источники звука", "Audio sources"), t!("Отметьте, в какие дорожки попадает каждый источник. Полоска показывает уровень после фильтров", "Choose which tracks each source goes to. The bar shows the level after filters"), |ui| {
            if widgets::ghost_button(ui, glyph::REFRESH, t!("Обновить устройства", "Refresh devices")).clicked() {
                refresh = true;
            }
        });
        let mut remove = None;
        let count = a.sources.len();
        for (i, s) in a.sources.iter_mut().enumerate() {
            widgets::framed(ui, 20.0, theme::white(6), Some(theme::LINE), egui::Margin::same(16.0), |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        widgets::toggle(ui, &mut s.enabled);
                        ui.add_space(4.0);
                        let icon = match s.kind {
                            AudioSourceKind::Output => glyph::AUDIO,
                            AudioSourceKind::Input => glyph::MIC,
                            AudioSourceKind::Process => glyph::APP,
                        };
                        ui.label(widgets::icon(icon, 16.0).color(theme::INK_2));
                        widgets::text_field(ui, egui::TextEdit::singleline(&mut s.name).desired_width(200.0).margin(vec2(12.0, 7.0)));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if count > 1 && widgets::icon_button(ui, glyph::DELETE, t!("Удалить источник", "Remove source")).clicked() {
                                remove = Some(i);
                            }
                            if let Some(meter) = frame.meters.get(&s.name) {
                                ui.add_space(6.0);
                                widgets::meter(ui, meter.level, meter.peak, (ui.available_width() - 12.0).clamp(60.0, 220.0));
                            }
                        });
                    });
                    ui.add_space(10.0);
                    match s.kind {
                        AudioSourceKind::Output | AudioSourceKind::Input => {
                            let list = devices.as_ref().map(|d| if s.kind == AudioSourceKind::Output { d.outputs.clone() } else { d.inputs.clone() }).unwrap_or_default();
                            let mut options = vec![("default".to_string(), t!("По умолчанию (следовать за Windows)", "Default (follow Windows)").to_string())];
                            options.extend(list.iter().map(|d| (d.id.clone(), d.name.clone())));
                            if !options.iter().any(|(id, _)| id == &s.device_id) {
                                options.push((s.device_id.clone(), t!("Устройство отключено", "Device disconnected").into()));
                            }
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(vec2(96.0, 24.0), Layout::left_to_right(Align::Center), |ui| {
                                    ui.label(widgets::faint(t!("Устройство", "Device")));
                                });
                                widgets::combo(ui, &format!("dev{i}"), &mut s.device_id, &options, 380.0);
                            });
                        }
                        AudioSourceKind::Process => {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(vec2(96.0, 24.0), Layout::left_to_right(Align::Center), |ui| {
                                    ui.label(widgets::faint(t!("Процесс", "Process")));
                                });
                                widgets::text_field(ui, egui::TextEdit::singleline(&mut s.process_exe).hint_text("game.exe").desired_width(200.0).margin(vec2(12.0, 7.0)));
                                if let Some(d) = &devices {
                                    ui.menu_button(t!("Выбрать из запущенных", "Pick a running app"), |ui| {
                                        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                                            let mut seen = std::collections::BTreeSet::new();
                                            for w in &d.windows {
                                                if seen.insert(w.exe.to_lowercase()) && ui.button(format!("{} · {}", w.exe, w.title.chars().take(40).collect::<String>())).clicked() {
                                                    s.process_exe = w.exe.clone();
                                                    ui.close_menu();
                                                }
                                            }
                                            ui.separator();
                                            for p in &d.processes {
                                                if seen.insert(p.to_lowercase()) && ui.button(p).clicked() {
                                                    s.process_exe = p.clone();
                                                    ui.close_menu();
                                                }
                                            }
                                        });
                                    });
                                }
                            });
                            ui.horizontal(|ui| {
                                widgets::toggle(ui, &mut s.exclude_from_system);
                                ui.label(if s.exclude_from_system { t!("Весь звук системы, кроме этого процесса", "All system audio except this process") } else { t!("Только звук этого процесса и его дочерних", "Only the audio of this process and its children") });
                            });
                            if devices.as_ref().map(|d| d.os_build < 20348).unwrap_or(false) {
                                ui.label(RichText::new(t!("Захват звука отдельных приложений требует Windows 11 (или Windows 10 сборки 20348+).", "Capturing audio of individual apps requires Windows 11 (or Windows 10 build 20348+).")).color(theme::AMBER));
                            }
                        }
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(vec2(96.0, 24.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.label(widgets::faint(t!("Громкость", "Volume")));
                        });
                        let mut percent = s.volume * 100.0;
                        if widgets::slider(ui, egui::Slider::new(&mut percent, 0.0..=300.0).suffix(" %").max_decimals(0)).changed() {
                            s.volume = percent / 100.0;
                        }
                        ui.add_space(14.0);
                        ui.label(widgets::faint(t!("Дорожки", "Tracks")));
                        for t in 0..MAX_AUDIO_TRACKS {
                            let mut on = s.tracks & (1 << t) != 0;
                            if widgets::chip_toggle(ui, &format!("{}", t + 1), &mut on).changed() {
                                if on {
                                    s.tracks |= 1 << t;
                                } else {
                                    s.tracks &= !(1 << t);
                                }
                            }
                        }
                    });
                    if s.kind == AudioSourceKind::Input || s.filters.any_enabled() {
                        ui.add_space(12.0);
                        filters_block(ui, i, &mut s.filters);
                    }
                    if s.kind == AudioSourceKind::Input && s.enabled {
                        ui.add_space(8.0);
                        mic_test_block(ui, i, s, &mut mic_test, &cache_dir);
                    }
                });
            ui.add_space(10.0);
        }
        if let Some(i) = remove {
            a.sources.remove(i);
        }
        ui.horizontal_wrapped(|ui| {
            if widgets::ghost_button(ui, glyph::AUDIO, t!("Звук устройства вывода", "Output device audio")).clicked() {
                let mut s = AudioSource::default_output();
                s.name = t!("Звук системы", "System audio").into();
                a.sources.push(s);
            }
            if widgets::ghost_button(ui, glyph::MIC, t!("Микрофон", "Microphone")).clicked() {
                let mut s = AudioSource::default_input();
                s.enabled = true;
                a.sources.push(s);
            }
            if widgets::ghost_button(ui, glyph::APP, t!("Звук приложения", "App audio")).clicked() {
                a.sources.push(AudioSource {
                    enabled: true,
                    kind: AudioSourceKind::Process,
                    device_id: String::new(),
                    name: t!("Игра", "Game").into(),
                    process_exe: String::new(),
                    volume: 1.0,
                    tracks: 0b1001,
                    exclude_from_system: false,
                    filters: Default::default(),
                });
            }
        });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Дорожки", "Tracks"), t!("Как раскладывать звук по дорожкам файла. Имена дорожек видны в видеоредакторах", "How audio is split into file tracks. Track names are visible in video editors"));
        let scheme = track_scheme(a);
        let mut picked = scheme.unwrap_or(TrackScheme::Custom);
        let mut options = vec![
            (TrackScheme::Combined, t!("Одна общая дорожка", "One shared track").to_string()),
            (TrackScheme::MixAndSeparate, t!("Общая + раздельные", "Shared + separate").to_string()),
            (TrackScheme::Separate, t!("Только раздельные", "Separate only").to_string()),
        ];
        if scheme.is_none() {
            options.push((TrackScheme::Custom, t!("Своя схема", "Custom layout").to_string()));
        }
        if widgets::segmented(ui, "track_scheme", &mut picked, &options, SegStyle::Solid) && picked != TrackScheme::Custom {
            apply_track_scheme(a, picked);
        }
        ui.add_space(6.0);
        ui.label(widgets::faint(match track_scheme(a) {
            Some(TrackScheme::Combined) => t!("Весь звук смешан в одну дорожку: любой плеер и мессенджер воспроизведут всё сразу.", "All audio is mixed into one track: any player or messenger will play everything at once."),
            Some(TrackScheme::MixAndSeparate) => t!("Дорожка 1 содержит общий микс, дальше каждый источник отдельно: при монтаже можно убрать или приглушить микрофон.", "Track 1 contains the full mix, then each source separately: you can remove or lower the microphone when editing."),
            Some(TrackScheme::Separate) => t!("Каждый источник на своей дорожке, без общего микса.", "Each source on its own track, without the full mix."),
            _ => t!("Дорожки выбраны вручную у источников.", "Tracks are chosen manually for each source."),
        }));
        ui.add_space(12.0);
        let used = a.track_count();
        for t in 0..used {
            ui.horizontal(|ui| {
                let (badge, _) = ui.allocate_exact_size(vec2(28.0, 28.0), egui::Sense::hover());
                ui.painter().circle(badge.center(), 14.0, theme::white(10), egui::Stroke::new(1.0_f32, theme::LINE_2));
                ui.painter().text(badge.center(), egui::Align2::CENTER_CENTER, format!("{}", t + 1), egui::FontId::new(13.0, theme::bold()), theme::INK);
                widgets::text_field(ui, egui::TextEdit::singleline(&mut a.track_names[t]).desired_width(240.0).margin(vec2(12.0, 7.0)));
                let members: Vec<String> = a.sources.iter().filter(|s| s.enabled && s.tracks & (1 << t) != 0).map(|s| s.name.clone()).collect();
                ui.label(widgets::faint(if members.is_empty() { t!("тишина", "silence").to_string() } else { members.join(", ") }));
                if a.default_track == t && used > 1 {
                    widgets::chip(ui, t!("по умолчанию", "default"), theme::GOOD);
                }
            });
            ui.add_space(4.0);
        }
        if used == 0 {
            ui.label(widgets::faint(t!("Звук не записывается: ни один источник не назначен на дорожку.", "Audio is not recorded: no source is assigned to a track.")));
        }
        ui.add_space(8.0);
        if used > 1 {
            let options: Vec<(usize, String)> = (0..used).map(|t| (t, format!("{} · {}", t + 1, a.track_names[t]))).collect();
            widgets::setting_row(ui, t!("Дорожка по умолчанию", "Default track"), t!("Её услышат плееры, Telegram, Discord и браузеры. Остальные переключаются в плеере (VLC: Аудио → Аудиодорожка)", "Players, Telegram, Discord and browsers will play this one. The rest can be switched in the player (VLC: Audio → Audio Track)"), |ui| {
                widgets::combo(ui, "default_track", &mut a.default_track, &options, 260.0);
            });
        }
        widgets::setting_row(ui, t!("Битрейт AAC на дорожку", "AAC bitrate per track"), t!("320 кбит/с: максимальное качество AAC. 192 кбит/с уже прозрачно для большинства", "320 kbps: maximum AAC quality. 192 kbps is already transparent for most people"), |ui| {
            widgets::combo(ui, "abitrate", &mut a.bitrate_kbps, &[(96, t!("96 кбит/с", "96 kbps").into()), (128, t!("128 кбит/с", "128 kbps").into()), (160, t!("160 кбит/с", "160 kbps").into()), (192, t!("192 кбит/с", "192 kbps").into()), (256, t!("256 кбит/с", "256 kbps").into()), (320, t!("320 кбит/с", "320 kbps").into())], 160.0);
        });
    });
    app.mic_test = mic_test;
    if refresh {
        app.remote.send(Outgoing::RefreshDevices);
    }
}

pub struct MicTest {
    source: usize,
    started: std::time::Instant,
    seconds: f32,
    level: std::sync::Arc<std::sync::atomic::AtomicU32>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    receiver: Option<crossbeam_channel::Receiver<Result<Vec<f32>, String>>>,
    raw: Option<std::sync::Arc<Vec<f32>>>,
    error: Option<String>,
    meter: f32,
    playing: Option<(bool, std::time::Instant, f32)>,
}

fn play_wav(path: Option<&std::path::Path>) {
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME, SND_NODEFAULT};
    if crate::util::sandboxed() {
        return;
    }
    unsafe {
        match path {
            Some(path) => {
                let wide = crate::util::WideString::new(&path.display().to_string());
                let _ = PlaySoundW(wide.pcwstr(), None, SND_FILENAME | SND_ASYNC | SND_NODEFAULT);
            }
            None => {
                let _ = PlaySoundW(windows::core::PCWSTR::null(), None, SND_ASYNC);
            }
        }
    }
}

fn render_test(raw: &[f32], source: &AudioSource, filtered: bool, path: &std::path::Path) -> Result<f32, String> {
    use crate::engine::audio_filters::FilterChain;
    let filters = if filtered { source.filters.clone() } else { AudioFilters::default() };
    let mut chain = FilterChain::new(&filters, source.volume);
    let mut out = Vec::new();
    let mut tail = raw.to_vec();
    tail.extend(std::iter::repeat_n(0.0, chain.latency_frames() as usize * 2));
    chain.process(&tail, &mut out);
    let skip = (chain.latency_frames() as usize * 2).min(out.len());
    let samples = &out[skip..];
    crate::engine::audio_capture::write_wav(path, samples).map_err(|e| e.to_string())?;
    Ok(samples.len() as f32 / 2.0 / crate::engine::audio_capture::SAMPLE_RATE as f32)
}

fn mic_test_block(ui: &mut egui::Ui, index: usize, source: &AudioSource, state: &mut Option<MicTest>, cache_dir: &std::path::Path) {
    use std::sync::atomic::Ordering;
    let ctx = ui.ctx().clone();
    if let Some(test) = state.as_mut() {
        if let Some(rx) = &test.receiver {
            if let Ok(result) = rx.try_recv() {
                test.receiver = None;
                match result {
                    Ok(raw) if !raw.is_empty() => test.raw = Some(std::sync::Arc::new(raw)),
                    Ok(_) => test.error = Some(t!("Микрофон ничего не прислал", "The microphone sent nothing").into()),
                    Err(err) => test.error = Some(err),
                }
            }
        }
    }
    let mine = state.as_ref().map(|t| t.source == index).unwrap_or(false);
    let recording = mine && state.as_ref().map(|t| t.receiver.is_some()).unwrap_or(false);
    ui.horizontal(|ui| {
        widgets::caps(ui, t!("Проверка микрофона", "Microphone test"));
        ui.add_space(6.0);
        ui.label(widgets::faint(t!("Скажите пару фраз, пощёлкайте мышью и клавиатурой, затем сравните звук", "Say a few phrases, click the mouse and keyboard, then compare the sound")));
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if recording {
            let test = state.as_mut().unwrap();
            let elapsed = test.started.elapsed().as_secs_f32();
            let peak = f32::from_bits(test.level.swap(0, Ordering::Relaxed));
            let target = widgets::level_to_fraction(peak);
            test.meter += (target - test.meter) * if target > test.meter { 0.5 } else { 0.12 };
            if widgets::button_sm(ui, widgets::Tone::Danger, glyph::STOP, &tf!("Стоп · {:.0} с", "Stop · {:.0} s", (test.seconds - elapsed).max(0.0).ceil()), true).clicked() {
                test.stop.store(true, Ordering::SeqCst);
            }
            ui.add_space(8.0);
            widgets::meter(ui, test.meter, test.meter, 220.0);
            widgets::animate_frame(&ctx);
            return;
        }
        if widgets::button_sm(ui, widgets::Tone::Ghost, glyph::MIC, if mine && state.as_ref().map(|t| t.raw.is_some()).unwrap_or(false) { t!("Записать заново", "Record again") } else { t!("Записать 5 секунд", "Record 5 seconds") }, true).clicked() {
            play_wav(None);
            let level = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (tx, rx) = crossbeam_channel::bounded(1);
            let config = source.clone();
            let thread_level = level.clone();
            let thread_stop = stop.clone();
            let notify = ctx.clone();
            std::thread::spawn(move || {
                if crate::util::sandboxed() {
                    let _ = tx.send(Ok(vec![0.1; 9600]));
                    return;
                }
                let result = crate::engine::audio_capture::record_source(&config, 5.0, &thread_level, &thread_stop).map_err(|e| format!("{e:#}"));
                let _ = tx.send(result);
                notify.request_repaint();
            });
            *state = Some(MicTest {
                source: index,
                started: std::time::Instant::now(),
                seconds: 5.0,
                level,
                stop,
                receiver: Some(rx),
                raw: None,
                error: None,
                meter: 0.0,
                playing: None,
            });
            return;
        }
        let Some(test) = state.as_mut().filter(|t| t.source == index) else { return };
        if let Some(err) = &test.error {
            ui.label(RichText::new(err).color(theme::AMBER));
            return;
        }
        let Some(raw) = test.raw.clone() else { return };
        ui.add_space(6.0);
        for (filtered, label, tone) in [(true, t!("С фильтрами", "With filters"), widgets::Tone::Light), (false, t!("Без фильтров", "Without filters"), widgets::Tone::Ghost)] {
            let active = test.playing.map(|(f, at, len)| f == filtered && at.elapsed().as_secs_f32() < len).unwrap_or(false);
            let glyph_code = if active { glyph::STOP } else { glyph::PLAY };
            if widgets::button_sm(ui, tone, glyph_code, label, true).clicked() {
                if active {
                    play_wav(None);
                    test.playing = None;
                } else {
                    let path = cache_dir.join(if filtered { "mic-test-filtered.wav" } else { "mic-test-raw.wav" });
                    match render_test(&raw, source, filtered, &path) {
                        Ok(len) => {
                            play_wav(Some(&path));
                            test.playing = Some((filtered, std::time::Instant::now(), len));
                        }
                        Err(err) => test.error = Some(err),
                    }
                }
            }
        }
        if let Some((_, at, len)) = test.playing {
            if at.elapsed().as_secs_f32() < len {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            } else {
                test.playing = None;
            }
        }
        ui.label(widgets::faint(t!("Запись лежит в кеше. Меняйте фильтры и слушайте снова: та же запись обработается заново", "The recording stays in the cache. Change the filters and listen again: the same recording is processed anew")));
    });
}

fn filter_row(ui: &mut egui::Ui, on: &mut bool, title: &str, hint: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        widgets::toggle(ui, on);
        ui.add_space(4.0);
        ui.allocate_ui_with_layout(vec2(230.0, 30.0), Layout::top_down(Align::Min), |ui| {
            ui.set_width(230.0);
            ui.label(widgets::medium(title, 14.0));
            ui.label(RichText::new(hint).size(12.0).color(theme::INK_3));
        });
        let room_for_two = (ui.available_width() - 290.0) / 2.0;
        ui.spacing_mut().slider_width = room_for_two.clamp(90.0, 170.0);
        ui.add_enabled_ui(*on, |ui| control(ui));
    });
    ui.add_space(6.0);
}

fn filters_block(ui: &mut egui::Ui, index: usize, f: &mut AudioFilters) {
    ui.horizontal(|ui| {
        widgets::caps(ui, t!("Фильтры", "Filters"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::button_sm(ui, Tone::Ghost, glyph::FILTER, t!("Рекомендуемые", "Recommended"), true).on_hover_text(t!("Шумоподавление, гейт, срез низких, компрессор и моно", "Noise suppression, gate, low cut, compressor and mono")).clicked() {
                *f = AudioFilters::recommended();
            }
            if f.any_enabled() && widgets::button_sm(ui, Tone::Ghost, "", t!("Выключить все", "Turn all off"), true).clicked() {
                *f = AudioFilters::default();
            }
        });
    });
    ui.add_space(6.0);
    ui.push_id(("filters", index), |ui| {
        filter_row(ui, &mut f.noise_suppression, t!("Шумоподавление", "Noise suppression"), t!("RNNoise: убирает вентиляторы, клавиатуру, гул", "RNNoise: removes fans, keyboard and hum"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut f.suppression_strength, 10..=100).suffix(" %").text(t!("сила", "strength")));
        });
        filter_row(ui, &mut f.gate, t!("Шумовой гейт", "Noise gate"), t!("Глушит микрофон, пока вы молчите", "Mutes the microphone while you are silent"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut f.gate_threshold_db, -80.0..=-10.0).suffix(t!(" дБ", " dB")).max_decimals(0).text(t!("порог", "threshold")));
        });
        filter_row(ui, &mut f.high_pass, t!("Срез низких частот", "Low cut"), t!("Убирает гул, удары по столу и шум ветра", "Removes hum, desk bumps and wind noise"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut f.high_pass_hz, 40..=300).suffix(t!(" Гц", " Hz")).text(t!("частота", "frequency")));
        });
        filter_row(ui, &mut f.compressor, t!("Компрессор", "Compressor"), t!("Выравнивает громкость: тихое громче, крик тише", "Evens out loudness: quiet gets louder, shouting gets quieter"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut f.compressor_threshold_db, -50.0..=-1.0).suffix(t!(" дБ", " dB")).max_decimals(0).text(t!("порог", "threshold")));
            widgets::slider(ui, egui::Slider::new(&mut f.compressor_ratio, 1.5..=20.0).prefix("1:").max_decimals(1).logarithmic(true));
        });
        filter_row(ui, &mut f.mono, t!("Моно", "Mono"), t!("Если микрофон слышно только в одном ухе", "If the microphone is heard in one ear only"), |_| {});
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackScheme {
    Combined,
    MixAndSeparate,
    Separate,
    Custom,
}

fn scheme_masks(sources: &[AudioSource], scheme: TrackScheme) -> Vec<u8> {
    let mut next = 0u8;
    sources
        .iter()
        .map(|s| {
            if !s.enabled {
                return s.tracks;
            }
            match scheme {
                TrackScheme::Combined => 0b1,
                TrackScheme::MixAndSeparate => {
                    next += 1;
                    0b1 | (1 << next.min(MAX_AUDIO_TRACKS as u8 - 1))
                }
                TrackScheme::Separate => {
                    let mask = 1 << next.min(MAX_AUDIO_TRACKS as u8 - 1);
                    next += 1;
                    mask
                }
                TrackScheme::Custom => s.tracks,
            }
        })
        .collect()
}

fn track_scheme(a: &AudioSettings) -> Option<TrackScheme> {
    let current: Vec<u8> = a.sources.iter().map(|s| s.tracks).collect();
    [TrackScheme::Combined, TrackScheme::MixAndSeparate, TrackScheme::Separate]
        .into_iter()
        .find(|&scheme| scheme_masks(&a.sources, scheme) == current)
}

fn apply_track_scheme(a: &mut AudioSettings, scheme: TrackScheme) {
    let masks = scheme_masks(&a.sources, scheme);
    for (s, mask) in a.sources.iter_mut().zip(masks) {
        s.tracks = mask;
    }
    let enabled: Vec<String> = a.sources.iter().filter(|s| s.enabled).map(|s| s.name.clone()).collect();
    match scheme {
        TrackScheme::Combined => a.track_names[0] = t!("Общий микс", "Full mix").into(),
        TrackScheme::MixAndSeparate => {
            a.track_names[0] = t!("Общий микс", "Full mix").into();
            for (i, name) in enabled.iter().enumerate().take(MAX_AUDIO_TRACKS - 1) {
                a.track_names[i + 1] = name.clone();
            }
        }
        TrackScheme::Separate => {
            for (i, name) in enabled.iter().enumerate().take(MAX_AUDIO_TRACKS) {
                a.track_names[i] = name.clone();
            }
        }
        TrackScheme::Custom => {}
    }
    a.default_track = 0;
}

pub fn replay(app: &mut App, ui: &mut egui::Ui, _frame: &Frame<'_>) {
    widgets::page_header(ui, t!("Настройки", "Settings"), t!("Повторы и запись", "Replays and recording"), t!("Длительность мгновенного повтора, хранение буфера и параметры длинной записи.", "Instant replay length, buffer storage and long recording options."));
    profile_bar(app, ui);
    let mut new_game = std::mem::take(&mut app.new_game);
    let editing = app.editing;
    let Some(draft) = app.draft.as_mut() else { return };
    let general = &mut draft.general;
    let Some(profile) = draft.profiles.get_mut(editing) else { return };
    let per_minute = estimate_mb_per_minute(&profile.video, &profile.audio);
    let r = &mut profile.replay;
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Мгновенный повтор", "Instant replay"), t!("Последние минуты постоянно хранятся в буфере и сохраняются по горячей клавише", "The last minutes are always kept in the buffer and saved with a hotkey"));
        widgets::setting_row(ui, t!("Длительность повтора", "Replay length"), t!("Сколько последних секунд попадает в клип", "How many of the last seconds go into the clip"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut r.duration_sec, 10..=1200).logarithmic(true).custom_formatter(|v, _| util::format_duration(v)));
        });
        widgets::setting_row(ui, t!("Короткий клип", "Short clip"), t!("Отдельная горячая клавиша для быстрых моментов", "A separate hotkey for quick moments"), |ui| {
            let max = r.duration_sec;
            widgets::slider(ui, egui::Slider::new(&mut r.short_clip_sec, 5..=max).custom_formatter(|v, _| util::format_duration(v)));
        });
        widgets::setting_row(ui, t!("Когда работает буфер", "When the buffer runs"), t!("«Только во время игр» включает запись при полноэкранном приложении и выключает после его закрытия", "“Only while gaming” turns recording on for a full-screen app and off after it closes"), |ui| {
            widgets::combo(
                ui,
                "activation",
                &mut r.activation,
                &[
                    (BufferActivation::Always, BufferActivation::Always.label().into()),
                    (BufferActivation::GamesOnly, BufferActivation::GamesOnly.label().into()),
                    (BufferActivation::Manual, BufferActivation::Manual.label().into()),
                ],
                240.0,
            );
        });
        if r.activation == BufferActivation::GamesOnly {
            ui.label(widgets::faint(t!("Игры определяются автоматически. Добавьте исполняемые файлы, чтобы буфер включался и для оконных игр:", "Games are detected automatically. Add executables to turn the buffer on for windowed games too:")));
            ui.horizontal_wrapped(|ui| {
                let mut remove = None;
                for (i, exe) in r.game_exes.iter().enumerate() {
                    if widgets::button_sm(ui, Tone::Ghost, glyph::CLOSE, exe, true).on_hover_text(t!("Убрать", "Remove")).clicked() {
                        remove = Some(i);
                    }
                }
                if let Some(i) = remove {
                    r.game_exes.remove(i);
                }
                widgets::text_field(ui, egui::TextEdit::singleline(&mut new_game).hint_text("game.exe").desired_width(160.0).margin(vec2(12.0, 8.0)));
                if widgets::ghost_button(ui, glyph::ADD, t!("Добавить", "Add")).clicked() && !new_game.trim().is_empty() {
                    r.game_exes.push(new_game.trim().to_string());
                    new_game.clear();
                }
            });
            ui.add_space(6.0);
        }
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Хранение буфера", "Buffer storage"), t!("В памяти быстрее всего. На диске можно держать длинные повторы без расхода ОЗУ", "Memory is the fastest. Disk can hold long replays without using RAM"));
        widgets::segmented(ui, "storage", &mut r.storage, &[(BufferStorage::Memory, t!("В оперативной памяти", "In memory").to_string()), (BufferStorage::Disk, t!("На диске", "On disk").to_string())], SegStyle::Solid);
        ui.add_space(12.0);
        let need = per_minute * r.duration_sec as f64 / 60.0;
        if r.storage == BufferStorage::Memory {
            widgets::setting_row(ui, t!("Предел памяти", "Memory limit"), t!("Если буфер не помещается, самые старые секунды отбрасываются", "If the buffer does not fit, the oldest seconds are dropped"), |ui| {
                widgets::slider(ui, egui::Slider::new(&mut r.max_memory_mb, 256..=16384).logarithmic(true).suffix(t!(" МБ", " MB")));
            });
            let color = if need > r.max_memory_mb as f64 { theme::AMBER } else { theme::INK_3 };
            ui.label(RichText::new(tf!("Для {} при текущем битрейте нужно ≈ {:.0} МБ", "{} at the current bitrate needs ≈ {:.0} MB", util::format_duration(r.duration_sec as f64), need)).color(color).size(13.0));
        } else {
            widgets::setting_row(ui, t!("Предел кеша на диске", "Disk cache limit"), t!("Общий для всех профилей. Если буфер упрётся в предел, самые старые секунды удаляются", "Shared by all profiles. If the buffer hits the limit, the oldest seconds are deleted"), |ui| {
                widgets::slider(ui, egui::Slider::new(&mut general.max_cache_gb, 1..=500).logarithmic(true).suffix(t!(" ГБ", " GB")));
            });
            let limit_mb = general.max_cache_gb as f64 * 1024.0;
            let need_text = util::format_bytes((need * 1024.0 * 1024.0) as u64);
            if need > limit_mb * 0.9 {
                ui.label(
                    RichText::new(tf!(
                        "Для {} при текущем битрейте нужно ≈ {need_text}, а предел кеша {} ГБ. Повтор получится короче - увеличьте предел", "{} at the current bitrate needs ≈ {need_text}, but the cache limit is {} GB. The replay will be shorter - raise the limit",
                        util::format_duration(r.duration_sec as f64),
                        general.max_cache_gb
                    ))
                    .color(theme::AMBER)
                    .size(13.0),
                );
            } else {
                ui.label(widgets::faint(tf!("Буфер займёт ≈ {need_text} на диске. Данные пишутся кусками по 64 МБ в скрытую служебную папку и удаляются автоматически. Папка задаётся в разделе «Общие».", "The buffer will take ≈ {need_text} on disk. Data is written in 64 MB pieces to a hidden service folder and deleted automatically. The folder is set in General.")));
            }
        }
    });
    widgets::gap(ui);
    let rec = &mut profile.recording;
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Полная запись", "Full recording"), t!("Файл пишется в устойчивом к сбоям формате и превращается в обычный MP4 при остановке", "The file is written in a crash-resistant format and becomes a regular MP4 when you stop"));
        widgets::setting_row(ui, t!("Начинать запись с содержимого буфера", "Start the recording with the buffer contents"), t!("Запись включит в себя последние минуты до нажатия кнопки", "The recording will include the last minutes before you pressed the button"), |ui| {
            widgets::toggle(ui, &mut rec.include_buffer);
        });
        widgets::setting_row(ui, t!("Делить запись на части", "Split the recording into parts"), t!("0 - одним файлом", "0 - a single file"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut rec.split_minutes, 0..=240).suffix(t!(" мин", " min")));
        });
    });
    app.new_game = new_game;
}

pub fn hotkeys(app: &mut App, ui: &mut egui::Ui, frame: &Frame<'_>) {
    widgets::page_header(ui, t!("Настройки", "Settings"), t!("Горячие клавиши", "Hotkeys"), t!("Работают в любой игре и приложении, даже когда окно Kage Replay закрыто.", "They work in any game or app, even when the Kage Replay window is closed."));
    if let Some(status) = frame.status {
        for err in &status.hotkey_errors {
            widgets::notice(ui, glyph::WARNING, theme::AMBER, err);
        }
    }
    let capture = app.capture;
    let Some(draft) = app.draft.as_mut() else { return };
    let mut start_capture = None;
    widgets::card(ui, |ui| {
        for action in HotkeyAction::ALL {
            let hotkey = draft.hotkeys.get(action);
            widgets::setting_row(ui, action.label(), "", |ui| {
                let capturing = capture == Some(action);
                let text = if capturing { t!("Нажмите сочетание…", "Press a shortcut…").to_string() } else { hotkey.label() };
                let fill = if capturing { widgets::alpha(theme::ACCENT, 0.18) } else { theme::white(10) };
                let stroke = if capturing { theme::ACCENT } else { theme::LINE_2 };
                let color = if hotkey.is_set() || capturing { theme::INK } else { theme::INK_3 };
                let button = egui::Button::new(widgets::medium(text, 14.0).color(color))
                    .fill(fill)
                    .stroke(egui::Stroke::new(1.0_f32, stroke))
                    .rounding(egui::Rounding::same(18.0))
                    .min_size(vec2(230.0, 36.0));
                if ui.add(button).clicked() {
                    start_capture = Some(action);
                }
            });
        }
        ui.add_space(4.0);
        ui.label(widgets::faint(t!("Нажмите на кнопку и введите сочетание. Esc - отмена, Backspace - убрать назначение.", "Click a button and press a shortcut. Esc - cancel, Backspace - clear.")));
    });
    if let Some(action) = start_capture {
        app.capture = Some(action);
    }
}

pub fn profiles(app: &mut App, ui: &mut egui::Ui) {
    widgets::page_header(
        ui,
        t!("Настройки", "Settings"),
        t!("Профили", "Profiles"),
        t!("Наборы настроек под разные задачи. Встроенный профиль не меняется: если изменить в нём что-то, рядом появится «Мой профиль» с вашими изменениями.", "Sets of settings for different tasks. The built-in profile never changes: if you edit it, “My profile” with your changes appears next to it."),
    );
    let dirty = app.dirty();
    let mut activate = None;
    let mut rename_start = None;
    let mut rename_commit = None;
    let mut duplicate = None;
    let mut delete = None;
    let rename = app.rename.clone();
    let Some(draft) = app.draft.as_mut() else { return };
    let active = draft.active_profile;
    let count = draft.profiles.len();
    for (i, p) in draft.profiles.iter().enumerate() {
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::icon_tile(ui, if i == active { glyph::STAR } else { glyph::PROFILE }, if i == active { 1.0 } else { 0.0 }, theme::INK_2);
                ui.add_space(4.0);
                match &rename {
                    Some((index, text)) if *index == i => {
                        let mut value = text.clone();
                        let response = widgets::text_field(ui, egui::TextEdit::singleline(&mut value).desired_width(240.0).margin(vec2(12.0, 7.0)));
                        if response.changed() {
                            rename_start = Some((i, value.clone()));
                        }
                        if response.lost_focus() || ui.button(t!("Готово", "Done")).clicked() {
                            rename_commit = Some((i, value));
                        }
                    }
                    _ => {
                        ui.label(widgets::tracked(&p.name, egui::FontId::new(17.0, theme::bold()), theme::INK, -0.3));
                    }
                }
                if i == active {
                    widgets::chip(ui, t!("Активный", "Active"), theme::GOOD);
                }
                if p.builtin {
                    widgets::chip(ui, t!("Не меняется", "Read-only"), theme::INK_3);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !p.builtin && count > 1 && widgets::icon_button(ui, glyph::DELETE, t!("Удалить", "Delete")).clicked() {
                        delete = Some(i);
                    }
                    if widgets::icon_button(ui, glyph::COPY, t!("Дублировать", "Duplicate")).clicked() {
                        duplicate = Some(i);
                    }
                    if !p.builtin && widgets::icon_button(ui, glyph::EDIT, t!("Переименовать", "Rename")).clicked() {
                        rename_start = Some((i, p.name.clone()));
                    }
                    if i != active && widgets::button_sm(ui, Tone::Light, glyph::CHECK, t!("Сделать активным", "Make active"), true).clicked() {
                        activate = Some(i);
                    }
                });
            });
            let fps = match p.video.fps {
                FpsMode::Fixed(f) => tf!("{f} к/с", "{f} fps"),
                FpsMode::MonitorRefresh => t!("частота монитора", "monitor refresh rate").into(),
            };
            let res = match p.video.resolution {
                ResolutionMode::Native => t!("исходное разрешение", "native resolution").to_string(),
                ResolutionMode::Height(h) => format!("{h}p"),
                ResolutionMode::Custom(w, h) => format!("{w}×{h}"),
            };
            ui.label(widgets::faint(tf!(
                "{} · {} · {} · {:.0} Мбит/с · повтор {} · {} дорож.", "{} · {} · {} · {:.0} Mbps · replay {} · tracks: {}",
                p.video.codec.short(),
                fps,
                res,
                p.video.bitrate_kbps as f64 / 1000.0,
                util::format_duration(p.replay.duration_sec as f64),
                p.audio.track_count()
            )));
        });
        widgets::gap(ui);
    }
    if widgets::button(ui, Tone::Ghost, glyph::ADD, t!("Новый профиль", "New profile"), true).clicked() {
        let name = draft.next_custom_name();
        draft.profiles.push(Profile::builtin().custom_copy(name));
    }
    if let Some((i, text)) = rename_start {
        app.rename = Some((i, text));
    }
    if let Some((i, text)) = rename_commit {
        let name = text.trim().to_string();
        let taken = crate::i18n::is_standard(&name, BUILTIN_PROFILE) || draft.profiles.iter().enumerate().any(|(j, p)| j != i && p.name == name);
        if let Some(p) = draft.profiles.get_mut(i).filter(|p| !p.builtin) {
            if !name.is_empty() && !taken {
                p.name = name;
            }
        }
        app.rename = None;
    }
    if let Some(i) = duplicate {
        let name = if draft.profiles[i].builtin { draft.next_custom_name() } else { tf!("{} (копия)", "{} (copy)", draft.profiles[i].name) };
        let copy = draft.profiles[i].custom_copy(name);
        draft.profiles.insert(i + 1, copy);
        if draft.active_profile > i {
            draft.active_profile += 1;
        }
        if app.editing > i {
            app.editing += 1;
        }
    }
    if let Some(i) = delete {
        draft.profiles.remove(i);
        if draft.active_profile >= draft.profiles.len() || draft.active_profile > i {
            draft.active_profile = draft.active_profile.saturating_sub(1);
        }
        if app.editing > i {
            app.editing -= 1;
        }
        app.editing = app.editing.min(draft.profiles.len() - 1);
    }
    if let Some(i) = activate {
        if dirty {
            draft.active_profile = i;
        } else {
            app.remote.command(Command::SetProfile(i));
        }
        app.editing = i;
    }
}

pub fn general(app: &mut App, ui: &mut egui::Ui) {
    widgets::page_header(ui, t!("Настройки", "Settings"), t!("Общие", "General"), t!("Запуск, уведомления, папки и приоритет.", "Startup, notifications, folders and priority."));
    let mut pick = None;
    let Some(draft) = app.draft.as_mut() else { return };
    let g = &mut draft.general;
    let mut language = g.language;
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Язык", "Language"), "");
        widgets::setting_row(ui, t!("Язык приложения", "App language"), t!("Меняется сразу. Имена ваших профилей и записей остаются как есть", "Changes right away. Your own profile and clip names stay as they are"), |ui| {
            let languages = [(Language::En, "English".to_string()), (Language::Ru, "Русский".to_string())];
            widgets::segmented(ui, "language_choice", &mut language, &languages, SegStyle::Solid);
        });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Запуск", "Startup"), "");
        widgets::setting_row(ui, t!("Запускать вместе с Windows", "Start with Windows"), t!("Kage Replay стартует в фоне и сидит в трее", "Kage Replay starts in the background and stays in the tray"), |ui| {
            widgets::toggle(ui, &mut g.autostart);
        });
        widgets::setting_row(ui, t!("Включать буфер при запуске", "Turn on the buffer at startup"), t!("Работает в режиме «Всегда»", "Works in the “Always” mode"), |ui| {
            widgets::toggle(ui, &mut g.start_buffer_on_launch);
        });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Уведомления", "Notifications"), "");
        widgets::setting_row(ui, t!("Всплывающие уведомления", "Pop-up notifications"), t!("Небольшая плашка в углу экрана, не перехватывает фокус игры", "A small panel in the corner of the screen, it never steals focus from the game"), |ui| {
            widgets::toggle(ui, &mut g.notifications);
        });
        widgets::setting_row(ui, t!("Звуковые сигналы", "Sound signals"), t!("Короткий сигнал при сохранении, старте и остановке записи", "A short sound on saving, starting and stopping a recording"), |ui| {
            widgets::toggle(ui, &mut g.sounds);
        });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Файлы", "Files"), "");
        widgets::setting_row(ui, t!("Папка для клипов и записей", "Folder for clips and recordings"), &g.output_dir.display().to_string(), |ui| {
            if widgets::ghost_button(ui, glyph::FOLDER, t!("Изменить", "Change")).clicked() {
                pick = Some(FolderTarget::Output);
            }
        });
        widgets::setting_row(ui, t!("Раскладывать по папкам игр", "Sort into game folders"), t!("Клипы попадают в подпапку с названием игры или приложения", "Clips go to a subfolder named after the game or app"), |ui| {
            widgets::toggle(ui, &mut g.organize_by_app);
        });
        widgets::setting_row(ui, t!("Папка дискового буфера", "Disk buffer folder"), &tf!("{}\nВременные куски буфера лежат в скрытой подпапке .kage-buffer и удаляются сами", "{}\nTemporary buffer pieces are kept in a hidden .kage-buffer subfolder and delete themselves", g.disk_buffer_dir.display()), |ui| {
            if widgets::ghost_button(ui, glyph::FOLDER, t!("Изменить", "Change")).clicked() {
                pick = Some(FolderTarget::DiskBuffer);
            }
        });
        widgets::setting_row(ui, t!("Остановить запись, если свободно меньше", "Stop recording when free space is below"), t!("Защита от переполнения диска", "Protects the disk from filling up"), |ui| {
            widgets::slider(ui, egui::Slider::new(&mut g.min_free_space_gb, 1..=100).suffix(t!(" ГБ", " GB")));
        });
    });
    widgets::gap(ui);
    widgets::card(ui, |ui| {
        widgets::section(ui, t!("Производительность", "Performance"), "");
        widgets::setting_row(ui, t!("Приоритет процесса", "Process priority"), t!("«Выше среднего» защищает запись от подтормаживаний при загрузке CPU", "“Above normal” protects the recording from stutter when the CPU is busy"), |ui| {
            widgets::combo(
                ui,
                "prio",
                &mut g.process_priority,
                &[
                    (ProcessPriority::Normal, ProcessPriority::Normal.label().into()),
                    (ProcessPriority::AboveNormal, ProcessPriority::AboveNormal.label().into()),
                    (ProcessPriority::High, ProcessPriority::High.label().into()),
                ],
                200.0,
            );
        });
        widgets::setting_row(ui, t!("Повышенный приоритет GPU", "Higher GPU priority"), t!("Захват не теряет кадры, когда игра нагружает видеокарту на 100%", "Capture does not lose frames when a game loads the graphics card to 100%"), |ui| {
            widgets::toggle(ui, &mut g.gpu_priority);
        });
    });
    app.switch_language(language);
    if let Some(target) = pick {
        app.folder_pick = Some((target, pick_folder()));
    }
    ui.add_space(24.0);
    ui.horizontal(|ui| {
        if widgets::button_sm(ui, Tone::Danger, glyph::POWER, t!("Закрыть Kage Replay полностью", "Quit Kage Replay completely"), true).clicked() {
            app.remote.command(Command::Quit);
        }
        ui.label(widgets::faint(t!("Фоновая служба завершится, горячие клавиши перестанут работать до следующего запуска.", "The background service will stop, and hotkeys will not work until the next launch.")));
    });
}
