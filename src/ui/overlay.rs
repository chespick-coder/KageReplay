use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Id, Pos2, Rect, Rounding, Sense, Shape, Stroke, Ui};
use parking_lot::Mutex;
use windows::Win32::Foundation::{HWND, RECT};

use super::clips::{recent_videos, RecentVideo};
use super::passive::{self, PassiveInput};
use super::theme;
use super::thumbs::Thumbs;
use super::widgets::{self, glyph};
use crate::config::{AppConfig, HotkeyAction};
use crate::engine::EngineStatus;
use crate::ipc::{self, Command, PendingClip, Request, Response};
use crate::util::{self, WideString};

pub const TITLE: &str = "Kage Replay Overlay";
const PANEL_WIDTH: f32 = 440.0;
const PAD: f32 = 26.0;
const CONTENT_HEIGHT: f32 = 1170.0;
const RECENT_COUNT: usize = 3;

#[derive(Default)]
struct Live {
    status: Option<EngineStatus>,
    config: Option<AppConfig>,
    connected: bool,
    levels: Vec<(String, f32)>,
    saving: Vec<PendingClip>,
    recent: Vec<RecentVideo>,
}

struct Overlay {
    live: Arc<Mutex<Live>>,
    monitor: Option<(RECT, f32)>,
    window: Option<(isize, i32, i32)>,
    revealed: i32,
    placed: bool,
    had_focus: bool,
    opened_at: f64,
    closing: Option<f64>,
    busy: bool,
    meters: [f32; 2],
    topmost_at: f64,
    thumbs: Thumbs,
    game: Option<isize>,
    passive: Option<PassiveInput>,
    cursor: Option<Pos2>,
}

pub fn close_existing() -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};
    let title = WideString::new(TITLE);
    unsafe {
        match FindWindowW(windows::core::PCWSTR::null(), title.pcwstr()) {
            Ok(hwnd) if !hwnd.0.is_null() => {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                true
            }
            _ => false,
        }
    }
}

fn foreground_monitor() -> Option<(RECT, f32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        Some((info.rcMonitor, dpi_x.max(96) as f32 / 96.0))
    }
}

fn set_reveal(hwnd: isize, width: i32, height: i32, visible: i32) {
    use windows::Win32::Graphics::Gdi::{CreateRectRgn, SetWindowRgn, HRGN};
    unsafe {
        let hwnd = HWND(hwnd as *mut _);
        if visible >= width {
            SetWindowRgn(hwnd, Some(HRGN::default()), true);
        } else {
            SetWindowRgn(hwnd, Some(CreateRectRgn(0, 0, visible.max(1), height)), true);
        }
    }
}

fn place_window(rect: RECT, scale: f32, activate: bool) -> Option<(isize, i32, i32)> {
    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND};
    use windows::Win32::UI::WindowsAndMessaging::*;
    let title = WideString::new(TITLE);
    unsafe {
        let hwnd = FindWindowW(windows::core::PCWSTR::null(), title.pcwstr()).ok().filter(|h| !h.0.is_null())?;
        let corners = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corners as *const _ as *const _, std::mem::size_of_val(&corners) as u32);
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let width = (PANEL_WIDTH * scale).round() as i32;
        let height = rect.bottom - rect.top;
        set_reveal(hwnd.0 as isize, width, height, 1);
        if !activate {
            passive::stay_inactive(hwnd);
        }
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), rect.left, rect.top, width, height, if activate { SWP_SHOWWINDOW } else { SWP_SHOWWINDOW | SWP_NOACTIVATE });
        if activate {
            take_focus(hwnd);
        }
        Some((hwnd.0 as isize, width, height))
    }
}

fn take_focus(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        let foreground = GetForegroundWindow();
        let other = GetWindowThreadProcessId(foreground, None);
        let current = GetCurrentThreadId();
        let attached = other != 0 && other != current && AttachThreadInput(current, other, true).as_bool();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(hwnd));
        if attached {
            let _ = AttachThreadInput(current, other, false);
        }
    }
}

fn keep_on_top(hwnd: isize) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        let _ = SetWindowPos(HWND(hwnd as *mut _), Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
    }
}

fn poll(live: Arc<Mutex<Live>>, ctx: egui::Context) {
    let mut client: Option<ipc::Client> = None;
    let mut config_at = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);
    let mut status_at = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);
    let mut scanned: Option<(Vec<u64>, Option<u64>, PathBuf)> = None;
    loop {
        if client.is_none() {
            client = ipc::Client::connect(Duration::from_millis(500)).ok();
        }
        let Some(c) = client.as_mut() else {
            live.lock().connected = false;
            ctx.request_repaint();
            std::thread::sleep(Duration::from_millis(400));
            continue;
        };
        let mut ok = true;
        if status_at.elapsed() >= Duration::from_millis(250) {
            status_at = Instant::now();
            match c.request(&Request::Status) {
                Ok(Response::Status(status)) => {
                    let status = *status;
                    let signature = (status.saving.iter().map(|p| p.id).collect::<Vec<_>>(), status.activity.first().map(|a| a.id));
                    let dir = live.lock().config.as_ref().map(|c| c.general.output_dir.clone());
                    let recent = match dir {
                        Some(dir) if scanned.as_ref().is_none_or(|(ids, head, scanned_dir)| (ids, head) != (&signature.0, &signature.1) || *scanned_dir != dir) => {
                            let found = recent_videos(&dir, RECENT_COUNT);
                            scanned = Some((signature.0, signature.1, dir));
                            Some(found)
                        }
                        _ => None,
                    };
                    let mut l = live.lock();
                    l.status = Some(status.engine);
                    l.saving = status.saving;
                    if let Some(recent) = recent {
                        l.recent = recent;
                    }
                    l.connected = true;
                }
                _ => ok = false,
            }
        }
        if ok {
            match c.request(&Request::Levels) {
                Ok(Response::Levels(levels)) => live.lock().levels = levels,
                _ => ok = false,
            }
        }
        if ok && config_at.elapsed() > Duration::from_secs(2) {
            if let Ok(Response::Config(config, _)) = c.request(&Request::Config) {
                live.lock().config = Some(*config);
                config_at = Instant::now();
            }
        }
        if !ok {
            client = None;
        }
        ctx.request_repaint();
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn run() {
    util::init_logging("overlay");
    let name = WideString::new("Local\\KageReplay.Overlay");
    let mutex = unsafe { windows::Win32::System::Threading::CreateMutexW(None, true, name.pcwstr()) };
    if unsafe { windows::Win32::Foundation::GetLastError() } == windows::Win32::Foundation::ERROR_ALREADY_EXISTS {
        close_existing();
        return;
    }
    let _mutex = mutex;
    let monitor = foreground_monitor();
    let game = passive::fullscreen_window();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_decorations(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_resizable(false)
            .with_visible(false)
            .with_active(game.is_none())
            .with_inner_size([PANEL_WIDTH, 720.0]),
        vsync: false,
        ..Default::default()
    };
    let result = eframe::run_native(TITLE, options, Box::new(move |cc| {
        theme::install(&cc.egui_ctx, super::reduced_motion());
        let live = Arc::new(Mutex::new(Live::default()));
        let thread_live = live.clone();
        let ctx = cc.egui_ctx.clone();
        std::thread::Builder::new().name("kage-overlay-poll".into()).spawn(move || poll(thread_live, ctx))?;
        Ok(Box::new(Overlay {
            live,
            monitor,
            window: None,
            revealed: 0,
            placed: false,
            had_focus: false,
            opened_at: 0.0,
            closing: None,
            busy: false,
            meters: [0.0; 2],
            topmost_at: 0.0,
            thumbs: Thumbs::new(cc.egui_ctx.clone()),
            game,
            passive: None,
            cursor: None,
        }))
    }));
    if let Err(err) = result {
        crate::log_error!("overlay failed: {err}");
    }
}

enum Action {
    Send(Command),
    Toggle(Command),
    OpenUi(Option<&'static str>),
    Play(PathBuf),
    Close,
}

impl Overlay {
    fn release_game(&mut self) {
        if self.passive.take().is_some() {
            if let Some((hwnd, _, _)) = self.window {
                take_focus(HWND(hwnd as *mut _));
            }
        }
    }

    fn dispatch(&mut self, ctx: &egui::Context, action: Action) {
        if util::sandboxed() {
            return;
        }
        match action {
            Action::Close => self.begin_close(ctx),
            Action::OpenUi(page) => {
                self.release_game();
                if let Ok(exe) = std::env::current_exe() {
                    let mut command = std::process::Command::new(exe);
                    command.arg("--ui");
                    if let Some(page) = page {
                        command.arg(page);
                    }
                    let _ = command.spawn();
                }
                self.begin_close(ctx);
            }
            Action::Play(path) => {
                self.release_game();
                if let Ok(exe) = std::env::current_exe() {
                    let _ = std::process::Command::new(exe).arg("--play").arg(path).spawn();
                }
                self.begin_close(ctx);
            }
            Action::Toggle(command) => {
                std::thread::spawn(move || {
                    let _ = ipc::send_command(command);
                });
            }
            Action::Send(command) => {
                if self.busy {
                    return;
                }
                self.busy = true;
                std::thread::spawn(move || {
                    let _ = ipc::send_command(command);
                });
                self.begin_close(ctx);
            }
        }
    }

    fn begin_close(&mut self, ctx: &egui::Context) {
        if self.closing.is_none() {
            self.closing = Some(ctx.input(|i| i.time));
        }
    }

    fn reveal(&mut self, progress: f32) {
        let Some((hwnd, width, height)) = self.window else { return };
        let visible = ((width as f32) * progress).round() as i32;
        if visible != self.revealed {
            self.revealed = visible;
            set_reveal(hwnd, width, height, visible);
        }
    }
}

fn hotkey_hint(config: Option<&AppConfig>, action: HotkeyAction) -> String {
    config.map(|c| c.hotkeys.get(action)).filter(|h| h.is_set()).map(|h| h.label()).unwrap_or_default()
}

fn section_title(ui: &Ui, top: f32, left: f32, text: &str) -> f32 {
    ui.painter().text(pos2(left, top), Align2::LEFT_TOP, text.to_uppercase(), FontId::new(11.5, theme::medium()), theme::INK_3);
    top + 26.0
}

struct Row<'a> {
    glyph: &'a str,
    title: &'a str,
    detail: &'a str,
    hotkey: &'a str,
    accent: Color32,
    enabled: bool,
}

fn action_row(ui: &mut Ui, rect: Rect, id: &str, row: Row<'_>) -> bool {
    let id = Id::new(("overlay_row", id));
    let response = ui.interact(rect, id, if row.enabled { Sense::click() } else { Sense::hover() });
    let hover = widgets::tween_bool(ui.ctx(), id.with("h"), row.enabled && response.hovered(), 0.16);
    let press = widgets::tween_bool(ui.ctx(), id.with("p"), row.enabled && response.is_pointer_button_down_on(), 0.1);
    let fade = if row.enabled { 1.0 } else { 0.4 };
    let rect = rect.shrink(1.5 * press);
    let painter = ui.painter();
    widgets::paint_box(painter, rect, 16.0, widgets::alpha(widgets::lerp_color(theme::white(8), theme::white(18), hover), fade), Some(widgets::lerp_color(theme::LINE, theme::LINE_3, hover)));
    let circle = pos2(rect.left() + 30.0, rect.center().y);
    painter.circle_filled(circle, 17.0, widgets::alpha(widgets::lerp_color(theme::white(14), row.accent, hover), fade));
    let ink = widgets::alpha(widgets::lerp_color(row.accent, theme::ON_LIGHT, hover), fade);
    painter.text(circle, Align2::CENTER_CENTER, row.glyph, FontId::new(15.0, theme::icons()), ink);
    let text_left = rect.left() + 58.0;
    let has_detail = !row.detail.is_empty();
    let title_y = if has_detail { rect.center().y - 9.0 } else { rect.center().y };
    painter.text(pos2(text_left, title_y), Align2::LEFT_CENTER, row.title, FontId::new(14.5, theme::medium()), widgets::alpha(theme::INK, fade));
    if has_detail {
        painter.text(pos2(text_left, rect.center().y + 10.0), Align2::LEFT_CENTER, row.detail, FontId::new(12.0, egui::FontFamily::Proportional), widgets::alpha(theme::INK_3, fade));
    }
    if !row.hotkey.is_empty() {
        let galley = painter.layout_no_wrap(row.hotkey.to_string(), FontId::new(11.5, theme::medium()), theme::INK_2);
        let chip = Rect::from_min_size(pos2(rect.right() - 14.0 - galley.size().x - 16.0, rect.center().y - 11.0), vec2(galley.size().x + 16.0, 22.0));
        widgets::paint_box(painter, chip, 11.0, widgets::alpha(theme::white(10), fade), Some(widgets::alpha(theme::LINE_2, fade)));
        painter.galley(chip.center() - galley.size() / 2.0, galley, widgets::alpha(theme::INK_2, fade));
    }
    if row.enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

enum Tile<'a> {
    Saving(&'a PendingClip),
    Ready(&'a RecentVideo),
}

fn spinner(painter: &egui::Painter, center: Pos2, radius: f32, time: f64) {
    let period = if theme::reduced_motion() { 1.8 } else { 1.0 };
    let start = (time / period).fract() as f32 * std::f32::consts::TAU;
    painter.circle_stroke(center, radius, Stroke::new(2.5_f32, theme::white(26)));
    let points: Vec<Pos2> = (0..=24).map(|i| start + i as f32 / 24.0 * std::f32::consts::TAU * 0.3).map(|a| center + vec2(a.cos(), a.sin()) * radius).collect();
    painter.add(Shape::line(points, Stroke::new(2.5_f32, theme::INK)));
}

fn ago(modified: SystemTime) -> String {
    let seconds = SystemTime::now().duration_since(modified).map(|d| d.as_secs()).unwrap_or(0);
    match seconds {
        0..60 => t!("только что", "just now").to_string(),
        60..3600 => tf!("{} мин назад", "{} min ago", seconds / 60),
        3600..86400 => tf!("{} ч назад", "{} h ago", seconds / 3600),
        _ => util::local_stamp(modified),
    }
}

fn duration_chip(painter: &egui::Painter, frame: Rect, seconds: f64) {
    let galley = painter.layout_no_wrap(util::format_duration(seconds), FontId::new(11.0, theme::medium()), theme::INK);
    let chip = Rect::from_min_size(frame.right_bottom() - vec2(galley.size().x + 12.0 + 6.0, 20.0 + 6.0), vec2(galley.size().x + 12.0, 20.0));
    painter.rect_filled(chip, Rounding::same(10.0), Color32::from_black_alpha(170));
    painter.galley(chip.center() - galley.size() / 2.0, galley, theme::INK);
}

fn clip_tile(ui: &mut Ui, frame: Rect, index: usize, tile: &Tile<'_>, thumbs: &mut Thumbs) -> bool {
    let id = Id::new(("overlay_recent", index));
    let ready = matches!(tile, Tile::Ready(_));
    let caption = Rect::from_min_max(pos2(frame.left(), frame.bottom() + 6.0), pos2(frame.right(), frame.bottom() + 40.0));
    let response = ui.interact(frame.union(caption), id, if ready { Sense::click() } else { Sense::hover() });
    let hover = widgets::tween_bool(ui.ctx(), id.with("h"), ready && response.hovered(), 0.16);
    let press = widgets::tween_bool(ui.ctx(), id.with("p"), ready && response.is_pointer_button_down_on(), 0.1);
    let frame = frame.shrink(1.5 * press);
    let painter = ui.painter().clone();
    let corner = 12.0;
    painter.rect_filled(frame, Rounding::same(corner), theme::white(8));
    let small = FontId::new(11.0, egui::FontFamily::Proportional);
    let (title, detail) = match tile {
        Tile::Saving(pending) => {
            let time = ui.input(|i| i.time);
            spinner(&painter, frame.center() - vec2(0.0, 7.0), 11.0, time);
            painter.text(frame.center() + vec2(0.0, 18.0), Align2::CENTER_CENTER, t!("Сохраняется", "Saving"), small.clone(), theme::INK_2);
            widgets::animate_frame(ui.ctx());
            let title = if pending.recording { t!("Запись", "Recording").to_string() } else if pending.label.is_empty() { t!("Повтор", "Replay").to_string() } else { pending.label.clone() };
            let detail = if pending.seconds > 0.0 { tf!("{} · только что", "{} · just now", util::format_duration(pending.seconds)) } else { t!("только что", "just now").to_string() };
            (title, detail)
        }
        Tile::Ready(video) => {
            match thumbs.get(ui.ctx(), &video.path) {
                Some(texture) => {
                    let size = texture.size_vec2();
                    let scale = (frame.width() / size.x).max(frame.height() / size.y);
                    let visible = vec2(frame.width() / (size.x * scale), frame.height() / (size.y * scale));
                    let uv = Rect::from_center_size(pos2(0.5, 0.5), visible);
                    let mut shape = egui::epaint::RectShape::filled(frame, Rounding::same(corner), Color32::WHITE);
                    shape.fill_texture_id = texture.id();
                    shape.uv = uv;
                    painter.add(shape);
                }
                None => {
                    painter.text(frame.center(), Align2::CENTER_CENTER, glyph::CLIPS, FontId::new(18.0, theme::icons()), theme::INK_4);
                }
            }
            if hover > 0.01 {
                painter.rect_filled(frame, Rounding::same(corner), Color32::from_black_alpha((90.0 * hover) as u8));
                painter.circle_filled(frame.center(), 17.0 * (0.85 + 0.15 * hover), widgets::alpha(theme::INK, hover));
                widgets::play_icon(&painter, frame.center(), 10.0, widgets::alpha(theme::ON_LIGHT, hover));
            }
            if let Some(seconds) = video.duration {
                duration_chip(&painter, frame, seconds);
            }
            let title = if video.folder.is_empty() { video.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default() } else { video.folder.clone() };
            (title, ago(video.modified))
        }
    };
    painter.rect_stroke(frame, Rounding::same(corner), Stroke::new(1.0_f32, widgets::lerp_color(theme::LINE, theme::LINE_3, hover)));
    let clip = painter.with_clip_rect(caption);
    let mut line = egui::text::LayoutJob::simple_singleline(title, FontId::new(12.5, theme::medium()), theme::INK);
    line.wrap = egui::text::TextWrapping::truncate_at_width(caption.width());
    clip.galley(caption.left_top(), ui.fonts(|f| f.layout_job(line)), theme::INK);
    clip.text(caption.left_top() + vec2(0.0, 18.0), Align2::LEFT_TOP, detail, small, theme::INK_3);
    ready && response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(t!("Открыть в плеере", "Open in player")).clicked()
}

fn audio_row(ui: &mut Ui, rect: Rect, glyph_code: &str, title: &str, level: f32, muted: bool, available: bool) -> bool {
    let painter = ui.painter().clone();
    widgets::paint_box(&painter, rect, 16.0, theme::white(6), Some(theme::LINE));
    let icon = pos2(rect.left() + 30.0, rect.center().y);
    painter.circle_filled(icon, 17.0, theme::white(12));
    painter.text(icon, Align2::CENTER_CENTER, glyph_code, FontId::new(15.0, theme::icons()), if muted { theme::INK_4 } else { theme::INK });
    let text_left = rect.left() + 58.0;
    painter.text(pos2(text_left, rect.top() + 18.0), Align2::LEFT_CENTER, title, FontId::new(14.0, theme::medium()), theme::INK);
    let state = if !available { t!("Нет источника", "No source") } else if muted { t!("Выключен", "Off") } else { "" };
    if !state.is_empty() {
        painter.text(pos2(rect.right() - 76.0, rect.top() + 18.0), Align2::RIGHT_CENTER, state, FontId::new(12.0, egui::FontFamily::Proportional), theme::INK_3);
    }
    let bar = Rect::from_min_max(pos2(text_left, rect.bottom() - 19.0), pos2(rect.right() - 76.0, rect.bottom() - 14.0));
    painter.rect_filled(bar, Rounding::same(2.5), theme::white(16));
    let fraction = if muted { 0.0 } else { widgets::level_to_fraction(level) };
    if fraction > 0.0 {
        let mut fill = bar;
        fill.set_width(bar.width() * fraction.clamp(0.0, 1.0));
        let color = if fraction > 0.92 { theme::RED } else if fraction > 0.75 { theme::AMBER } else { theme::LIVE };
        painter.rect_filled(fill, Rounding::same(2.5), color);
    }
    let switch = Rect::from_min_size(pos2(rect.right() - 62.0, rect.center().y - 13.0), vec2(46.0, 26.0));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(switch));
    let mut on = !muted;
    available && widgets::toggle(&mut child, &mut on).on_hover_text(if muted { t!("Включить", "Turn on") } else { t!("Выключить", "Turn off") }).clicked()
}

impl eframe::App for Overlay {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        let c = theme::PANEL;
        [c.r() as f32 / 255.0, c.g() as f32 / 255.0, c.b() as f32 / 255.0, 1.0]
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        if let Some(input) = &self.passive {
            if let Some(cursor) = input.feed(raw_input, ctx.pixels_per_point()) {
                self.cursor = Some(cursor);
            }
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.paint(ctx);
    }
}

impl Overlay {
    fn paint(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        if !self.placed {
            self.placed = true;
            match self.monitor.and_then(|(rect, scale)| place_window(rect, scale, self.game.is_none())) {
                Some(window) => {
                    if self.game.is_some() {
                        self.passive = PassiveInput::start(window.1, window.2);
                        if self.passive.is_none() {
                            self.game = None;
                            take_focus(HWND(window.0 as *mut _));
                        }
                    }
                    self.window = Some(window);
                    self.revealed = 1;
                }
                None => ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true)),
            }
            self.opened_at = now;
            ctx.request_repaint();
        }
        if let Some((hwnd, _, _)) = self.window {
            if now - self.topmost_at > 0.25 {
                self.topmost_at = now;
                keep_on_top(hwnd);
                if self.passive.is_some() {
                    passive::stay_inactive(HWND(hwnd as *mut _));
                }
            }
        }
        let focused = ctx.input(|i| i.focused);
        if let Some(input) = &self.passive {
            let left_game = self.game.is_some_and(|game| !passive::still_in_front(game));
            if input.escape_pressed() || left_game {
                self.begin_close(ctx);
            }
        } else if focused {
            self.had_focus = true;
        } else if self.had_focus {
            self.begin_close(ctx);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.begin_close(ctx);
        }
        let appear = widgets::ease(((now - self.opened_at) as f32 / widgets::dur(0.26)).clamp(0.0, 1.0));
        let vanish = self.closing.map(|t| widgets::ease_in_out(((now - t) as f32 / widgets::dur(0.18)).clamp(0.0, 1.0))).unwrap_or(0.0);
        let progress = appear * (1.0 - vanish);
        self.reveal(progress);
        if self.closing.is_some() && vanish >= 1.0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if appear < 1.0 || self.closing.is_some() {
            widgets::animate_frame(ctx);
        }
        let (status, config, connected, levels, saving, recent) = {
            let l = self.live.lock();
            (l.status.clone(), l.config.clone(), l.connected, l.levels.clone(), l.saving.clone(), l.recent.clone())
        };
        let thumbs = &mut self.thumbs;
        let e = status.as_ref();
        let mic_names: Vec<String> = e.map(|e| e.audio.iter().filter(|a| a.mic).map(|a| a.name.clone()).collect()).unwrap_or_default();
        let system_names: Vec<String> = e.map(|e| e.audio.iter().filter(|a| !a.mic).map(|a| a.name.clone()).collect()).unwrap_or_default();
        let peak_of = |names: &[String]| levels.iter().filter(|(n, _)| names.contains(n)).map(|(_, l)| *l).fold(0.0f32, f32::max);
        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 0.1);
        for (meter, peak) in self.meters.iter_mut().zip([peak_of(&system_names), peak_of(&mic_names)]) {
            *meter = if peak > *meter { peak } else { *meter * (0.02f32).powf(dt) };
        }
        let mut action = None;
        egui::CentralPanel::default().frame(egui::Frame::none()).show(ctx, |ui| {
            let window = ui.max_rect();
            ui.painter().rect_filled(window, Rounding::ZERO, theme::PANEL);
            ui.painter().line_segment([pos2(window.right() - 0.5, window.top()), pos2(window.right() - 0.5, window.bottom())], Stroke::new(1.0_f32, theme::LINE_2));
            let shift = (progress - 1.0) * window.width();
            egui::ScrollArea::vertical().auto_shrink([false; 2]).show(ui, |ui| {
                let height = CONTENT_HEIGHT.max(window.height());
                let (area, _) = ui.allocate_exact_size(vec2(window.width(), height), Sense::hover());
                let left = area.left() + PAD + shift;
                let width = area.width() - PAD * 2.0;
                let top = area.top();
                let painter = ui.painter().clone();

                let logo = Rect::from_min_size(pos2(left, top + 26.0), vec2(40.0, 40.0));
                super::paint_logo(ui, logo);
                painter.text(pos2(logo.right() + 14.0, logo.top() + 1.0), Align2::LEFT_TOP, util::APP_NAME, FontId::new(17.0, theme::bold()), theme::INK);
                let recording = e.map(|e| e.recording.active).unwrap_or(false);
                let buffer = e.map(|e| e.buffer_active).unwrap_or(false);
                let (dot, live, line) = if !connected {
                    (theme::AMBER, false, t!("Подключение к службе…", "Connecting to the service…").to_string())
                } else if recording {
                    (theme::REC, true, tf!("Идёт запись {}", "Recording {}", util::format_duration(e.map(|e| e.recording.elapsed_sec).unwrap_or(0.0))))
                } else if buffer {
                    (theme::LIVE, true, tf!("Буфер {}", "Buffer {}", util::format_duration(e.map(|e| e.buffered_seconds).unwrap_or(0.0))))
                } else {
                    (theme::INK_4, false, t!("Захват выключен", "Capture is off").to_string())
                };
                widgets::paint_status_dot(ui, pos2(logo.right() + 20.0, logo.bottom() - 8.0), dot, live);
                painter.text(pos2(logo.right() + 34.0, logo.bottom() - 8.0), Align2::LEFT_CENTER, line, FontId::new(13.0, theme::medium()), theme::INK_2);

                let close = Rect::from_center_size(pos2(left + width - 17.0, logo.center().y), vec2(34.0, 34.0));
                let close_response = ui.interact(close, Id::new("overlay_close"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                let close_hover = widgets::tween_bool(ui.ctx(), Id::new("overlay_close_h"), close_response.hovered(), 0.16);
                painter.circle(close.center(), 17.0, widgets::lerp_color(theme::white(8), theme::white(24), close_hover), Stroke::new(1.0_f32, theme::LINE));
                painter.text(close.center(), Align2::CENTER_CENTER, glyph::CLOSE, FontId::new(12.0, theme::icons()), theme::INK);
                if close_response.clicked() {
                    action = Some(Action::Close);
                }

                let cfg = config.as_ref();
                let profile = cfg.map(|c| c.profile());
                let full = profile.map(|p| p.replay.duration_sec).unwrap_or(0);
                let short = profile.map(|p| p.replay.short_clip_sec).unwrap_or(30);
                let row_height = 58.0;
                let row_gap = 10.0;
                let row_rect = |y: f32| Rect::from_min_size(pos2(left, y), vec2(width, row_height));

                let mut y = section_title(ui, logo.bottom() + 30.0, left, t!("Мгновенный повтор", "Instant replay"));
                let switch = Rect::from_min_size(pos2(left, y), vec2(width, 26.0));
                let mut bar = ui.new_child(egui::UiBuilder::new().max_rect(switch).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let mut on = buffer;
                if widgets::toggle(&mut bar, &mut on).clicked() && connected {
                    action = Some(Action::Toggle(Command::ToggleBuffer));
                }
                bar.add_space(10.0);
                bar.label(widgets::medium(if buffer { t!("Буфер включён", "Buffer is on") } else { t!("Буфер выключен", "Buffer is off") }, 14.0).color(theme::INK));
                y += 26.0 + 14.0;
                let save_detail = if full > 0 { tf!("Последние {}", "Last {}", util::format_duration(full as f64)) } else { String::new() };
                let save_hotkey = hotkey_hint(cfg, HotkeyAction::SaveReplay);
                if action_row(ui, row_rect(y), "save", Row { glyph: glyph::SAVE, title: t!("Сохранить повтор", "Save replay"), detail: &save_detail, hotkey: &save_hotkey, accent: theme::INK, enabled: connected && buffer }) {
                    action = Some(Action::Toggle(Command::SaveReplay(None)));
                }
                y += row_height + row_gap;
                let short_detail = tf!("Последние {short} с", "Last {short} s");
                let short_hotkey = hotkey_hint(cfg, HotkeyAction::SaveShortReplay);
                if action_row(ui, row_rect(y), "short", Row { glyph: glyph::REPLAY, title: t!("Короткий клип", "Short clip"), detail: &short_detail, hotkey: &short_hotkey, accent: theme::INK, enabled: connected && buffer }) {
                    action = Some(Action::Toggle(Command::SaveReplay(Some(short))));
                }
                y += row_height + 26.0;

                y = section_title(ui, y, left, t!("Последние клипы", "Recent clips"));
                let tiles: Vec<Tile<'_>> = saving.iter().rev().map(Tile::Saving).chain(recent.iter().map(Tile::Ready)).take(RECENT_COUNT).collect();
                let tile_gap = 10.0;
                let tile_width = ((width - tile_gap * (RECENT_COUNT - 1) as f32) / RECENT_COUNT as f32).floor();
                let tile_height = (tile_width * 9.0 / 16.0).round();
                if tiles.is_empty() {
                    let empty = Rect::from_min_size(pos2(left, y), vec2(width, tile_height));
                    widgets::paint_box(&painter, empty, 12.0, theme::white(5), Some(theme::LINE));
                    painter.text(empty.center(), Align2::CENTER_CENTER, if connected { t!("Здесь появятся сохранённые клипы", "Saved clips will appear here") } else { t!("Нет связи со службой", "No connection to the service") }, FontId::new(12.5, egui::FontFamily::Proportional), theme::INK_3);
                }
                for (index, tile) in tiles.iter().enumerate() {
                    let frame = Rect::from_min_size(pos2(left + index as f32 * (tile_width + tile_gap), y), vec2(tile_width, tile_height));
                    if clip_tile(ui, frame, index, tile, thumbs) {
                        if let Tile::Ready(video) = tile {
                            action = Some(Action::Play(video.path.clone()));
                        }
                    }
                }
                y += tile_height + 40.0 + 22.0;

                y = section_title(ui, y, left, t!("Запись", "Recording"));
                let record_detail = if recording { tf!("Идёт {}", "Running {}", util::format_duration(e.map(|e| e.recording.elapsed_sec).unwrap_or(0.0))) } else { t!("Запись экрана в файл", "Record the screen to a file").to_string() };
                let record_hotkey = hotkey_hint(cfg, HotkeyAction::ToggleRecording);
                let record_title = if recording { t!("Остановить запись", "Stop recording") } else { t!("Начать запись", "Start recording") };
                if action_row(ui, row_rect(y), "record", Row { glyph: if recording { glyph::STOP } else { glyph::RECORD }, title: record_title, detail: &record_detail, hotkey: &record_hotkey, accent: theme::REC, enabled: connected }) {
                    action = Some(Action::Send(Command::ToggleRecording));
                }
                y += row_height + row_gap;
                let shot_hotkey = hotkey_hint(cfg, HotkeyAction::Screenshot);
                if action_row(ui, row_rect(y), "shot", Row { glyph: glyph::CAMERA, title: t!("Скриншот", "Screenshot"), detail: t!("PNG в исходном разрешении", "PNG at native resolution"), hotkey: &shot_hotkey, accent: theme::INK, enabled: connected }) {
                    action = Some(Action::Send(Command::Screenshot));
                }
                y += row_height + 26.0;

                y = section_title(ui, y, left, t!("Нагрузка", "Load"));
                let video = e.and_then(|e| e.video.first());
                let process = e.map(|e| &e.process);
                let peak = process.map(|p| p.cpu_peak).unwrap_or(0.0);
                let cells = [
                    (0.42, t!("Битрейт", "Bitrate"), video.map(|v| tf!("{:.1} Мбит/с", "{:.1} Mbps", v.bitrate_kbps / 1000.0)), theme::INK),
                    (0.29, t!("CPU сейчас", "CPU now"), process.map(|p| format!("{:.2} %", p.cpu_now)), theme::INK),
                    (0.29, t!("CPU максимум", "CPU peak"), process.map(|p| format!("{:.2} %", p.cpu_peak)), if peak > 10.0 { theme::AMBER } else { theme::INK }),
                ];
                let mut x = left;
                for (share, label, value, color) in cells {
                    let cell = Rect::from_min_size(pos2(x, y), vec2(width * share, 52.0));
                    let mut column = ui.new_child(egui::UiBuilder::new().max_rect(cell));
                    widgets::stat(&mut column, label, value.unwrap_or_else(|| "-".into()), color);
                    x += width * share;
                }
                y += 52.0 + 26.0;

                y = section_title(ui, y, left, t!("Звук", "Audio"));
                let audio_height = 58.0;
                let muted_system = e.map(|e| e.muted_system).unwrap_or(false);
                let muted_mic = e.map(|e| e.muted_mic).unwrap_or(false);
                if audio_row(ui, Rect::from_min_size(pos2(left, y), vec2(width, audio_height)), glyph::AUDIO, t!("Звук системы", "System audio"), self.meters[0], muted_system, connected && !system_names.is_empty()) {
                    action = Some(Action::Toggle(Command::ToggleMute { mic: false }));
                }
                y += audio_height + row_gap;
                if audio_row(ui, Rect::from_min_size(pos2(left, y), vec2(width, audio_height)), glyph::MIC, t!("Микрофон", "Microphone"), self.meters[1], muted_mic, connected && !mic_names.is_empty()) {
                    action = Some(Action::Toggle(Command::ToggleMute { mic: true }));
                }
                y += audio_height + 22.0;
                if let Some(name) = profile.map(|p| p.name.clone()) {
                    let game = e.and_then(|e| e.game_detected.clone()).map(|g| tf!(" · игра: {g}", " · game: {g}")).unwrap_or_default();
                    painter.text(pos2(left, y), Align2::LEFT_TOP, tf!("Профиль: {name}{game}", "Profile: {name}{game}"), FontId::new(12.5, egui::FontFamily::Proportional), theme::INK_3);
                }

                let bottom = area.bottom() - PAD;
                let hint = match hotkey_hint(cfg, HotkeyAction::Overlay) {
                    h if h.is_empty() => t!("Esc - закрыть", "Esc - close").to_string(),
                    h => tf!("Esc или {h} - закрыть", "Esc or {h} - close"),
                };
                painter.text(pos2(left, bottom), Align2::LEFT_BOTTOM, hint, FontId::new(12.0, egui::FontFamily::Proportional), theme::INK_3);
                let buttons = Rect::from_min_max(pos2(left, bottom - 64.0), pos2(left + width, bottom - 26.0));
                let mut bar = ui.new_child(egui::UiBuilder::new().max_rect(buttons).layout(egui::Layout::left_to_right(egui::Align::Center)));
                if widgets::ghost_button(&mut bar, glyph::CLIPS, t!("Клипы", "Clips")).clicked() {
                    action = Some(Action::OpenUi(Some("clips")));
                }
                if widgets::ghost_button(&mut bar, glyph::OPEN, t!("Открыть Kage Replay", "Open Kage Replay")).clicked() {
                    action = Some(Action::OpenUi(None));
                }
            });
        });
        if let Some(cursor) = self.cursor.filter(|_| self.passive.is_some()) {
            passive::paint_cursor(ctx, cursor);
        }
        if let Some(action) = action {
            self.dispatch(ctx, action);
        }
        ctx.request_repaint_after(Duration::from_millis(if self.passive.is_some() { 8 } else { 33 }));
    }
}

#[cfg(feature = "selftest")]
pub struct TestOverlay(Overlay);

#[cfg(feature = "selftest")]
impl TestOverlay {
    pub fn new(ctx: &egui::Context) -> Self {
        Self(Overlay {
            live: Default::default(),
            monitor: None,
            window: None,
            revealed: 0,
            placed: false,
            had_focus: false,
            opened_at: 0.0,
            closing: None,
            busy: false,
            meters: [0.0; 2],
            topmost_at: 0.0,
            thumbs: Thumbs::new(ctx.clone()),
            game: None,
            passive: None,
            cursor: None,
        })
    }

    pub fn feed(&mut self, status: EngineStatus, config: Option<AppConfig>, connected: bool, levels: Vec<(String, f32)>, saving: Vec<PendingClip>, clips: &std::path::Path) {
        *self.0.live.lock() = Live { status: Some(status), config, connected, levels, saving, recent: recent_videos(clips, RECENT_COUNT) };
    }

    pub fn paint(&mut self, ctx: &egui::Context) {
        self.0.paint(ctx);
    }
}

#[cfg(feature = "selftest")]
pub fn snapshot(out: &std::path::Path, height: f32) -> anyhow::Result<()> {
    let ctx = egui::Context::default();
    theme::install(&ctx, false);
    let config = AppConfig::load();
    let recent = recent_videos(&config.general.output_dir, RECENT_COUNT);
    let live = Live {
        config: Some(config),
        connected: true,
        saving: vec![PendingClip { id: 1, recording: false, seconds: 120.0, label: "Stalzone".into() }],
        recent,
        ..Default::default()
    };
    let mut overlay = Overlay {
        live: Arc::new(Mutex::new(live)),
        monitor: None,
        window: None,
        revealed: 0,
        placed: true,
        had_focus: false,
        opened_at: -10.0,
        closing: None,
        busy: false,
        meters: [0.0; 2],
        topmost_at: 0.0,
        thumbs: Thumbs::new(ctx.clone()),
        game: None,
        passive: None,
        cursor: None,
    };
    super::snapshot_ui(&ctx, PANEL_WIDTH, height, out, 90, |ctx| overlay.paint(ctx))
}
