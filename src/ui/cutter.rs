use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Receiver;
use eframe::egui::{self, pos2, vec2, Align, Align2, Color32, ColorImage, FontId, Id, Key, Layout, Rect, Rounding, Sense, Stroke, TextureHandle, TextureOptions, Ui, UiBuilder};
use eframe::epaint::RectShape;

use super::player::PlayerView;
use super::theme;
use super::video_gl::{self, VideoSurface};
use super::widgets::{self, glyph, Tone};
use crate::daemon::shell;
use crate::engine::cut::{self, ExportRequest, Progress, Segment, SourceInfo};
use crate::engine::playback::Playback;
use crate::util;

const STRIP: usize = 16;
const PAUSE: &str = "\u{E769}";
const MIN_LENGTH: f64 = 0.1;

struct Track {
    stream: usize,
    name: String,
    on: bool,
}

struct Job {
    progress: Arc<Progress>,
    result: Receiver<Result<PathBuf, String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edge {
    Start,
    End,
}

struct Drag {
    segment: usize,
    edge: Edge,
    was_playing: bool,
}

pub struct CutterView {
    path: PathBuf,
    export_dir: PathBuf,
    name: String,
    playback: Option<Playback>,
    loading: Option<Receiver<Result<(Playback, SourceInfo), String>>>,
    info: Option<SourceInfo>,
    error: Option<String>,
    surface: VideoSurface,
    fallback: Option<TextureHandle>,
    strip: Vec<Option<TextureHandle>>,
    strip_rx: Option<Receiver<(usize, ColorImage)>>,
    strip_cancel: Arc<AtomicBool>,
    segments: Vec<Segment>,
    selected: Option<usize>,
    drag: Option<Drag>,
    scrub_was_playing: Option<bool>,
    last_seek_sent: f64,
    last_skip: f64,
    tracks: Vec<Track>,
    job: Option<Job>,
    finished: Option<Result<PathBuf, String>>,
    exported: Option<PathBuf>,
    volume: f32,
    opened_at: f64,
    closing: bool,
}

fn precise(seconds: f64) -> String {
    let centis = (seconds.max(0.0) * 100.0).round() as u64;
    let (h, m, s, c) = (centis / 360_000, (centis / 6000) % 60, (centis / 100) % 60, centis % 100);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{c:02}")
    } else {
        format!("{m}:{s:02}.{c:02}")
    }
}

fn cover_uv(image: egui::Vec2, target: Rect) -> Rect {
    let image_aspect = image.x / image.y.max(1.0);
    let box_aspect = target.width() / target.height().max(1.0);
    if image_aspect > box_aspect {
        let w = box_aspect / image_aspect;
        Rect::from_min_max(pos2((1.0 - w) / 2.0, 0.0), pos2((1.0 + w) / 2.0, 1.0))
    } else {
        let h = image_aspect / box_aspect;
        Rect::from_min_max(pos2(0.0, (1.0 - h) / 2.0), pos2(1.0, (1.0 + h) / 2.0))
    }
}

fn side_rounding(radius: f32, left: bool, right: bool) -> Rounding {
    Rounding {
        nw: if left { radius } else { 0.0 },
        sw: if left { radius } else { 0.0 },
        ne: if right { radius } else { 0.0 },
        se: if right { radius } else { 0.0 },
    }
}

impl CutterView {
    pub fn new(ctx: &egui::Context, path: PathBuf, export_dir: PathBuf, volume: f32) -> Self {
        let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let now = ctx.input(|i| i.time);
        let mut view = Self {
            name: format!("{stem} (обрезка)"),
            path,
            export_dir,
            playback: None,
            loading: None,
            info: None,
            error: None,
            surface: VideoSurface::new(),
            fallback: None,
            strip: (0..STRIP).map(|_| None).collect(),
            strip_rx: None,
            strip_cancel: Arc::new(AtomicBool::new(false)),
            segments: Vec::new(),
            selected: None,
            drag: None,
            scrub_was_playing: None,
            last_seek_sent: 0.0,
            last_skip: 0.0,
            tracks: Vec::new(),
            job: None,
            finished: None,
            exported: None,
            volume,
            opened_at: now,
            closing: false,
        };
        view.load(ctx);
        view
    }

    pub fn covers_screen(&self, ctx: &egui::Context) -> bool {
        !self.closing && ctx.input(|i| i.time) - self.opened_at > widgets::dur(0.25) as f64
    }

    pub fn exported(&self) -> Option<&PathBuf> {
        self.exported.as_ref()
    }

    fn load(&mut self, ctx: &egui::Context) {
        let path = self.path.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let notify = ctx.clone();
        std::thread::spawn(move || {
            let result = cut::probe(&path).and_then(|info| Playback::open(&path, 1920, 1080).map(|p| (p, info))).map_err(|e| format!("{e:#}"));
            let _ = tx.send(result);
            notify.request_repaint();
        });
        self.loading = Some(rx);
        let path = self.path.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        let notify = ctx.clone();
        let cancel = self.strip_cancel.clone();
        std::thread::spawn(move || {
            let _ = cut::thumbnails(&path, STRIP, 90, |slot, width, height, rgba| {
                let _ = tx.send((slot, ColorImage::from_rgba_unmultiplied([width, height], &rgba)));
                notify.request_repaint();
                !cancel.load(Ordering::Relaxed)
            });
        });
        self.strip_rx = Some(rx);
    }

    fn duration(&self) -> f64 {
        self.info.as_ref().map(|i| i.duration).or_else(|| self.playback.as_ref().map(|p| p.info.duration)).unwrap_or(0.0)
    }

    fn frame(&self) -> f64 {
        1.0 / self.info.as_ref().map(|i| i.fps).filter(|f| *f > 1.0).unwrap_or(60.0)
    }

    fn snap(&self, seconds: f64) -> f64 {
        let frame = self.frame();
        ((seconds / frame).round() * frame).clamp(0.0, self.duration())
    }

    fn position(&self) -> f64 {
        self.playback.as_ref().map(|p| p.position()).unwrap_or(0.0)
    }

    fn total(&self) -> f64 {
        self.segments.iter().map(|s| s.end - s.start).sum()
    }

    fn segment_at(&self, seconds: f64) -> Option<usize> {
        let half = self.frame() / 2.0;
        self.segments.iter().position(|s| seconds >= s.start - half && seconds < s.end - half)
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.loading {
            match rx.try_recv() {
                Ok(Ok((playback, info))) => {
                    self.loading = None;
                    playback.set_volume(self.volume);
                    playback.seek(0.0);
                    self.segments = vec![Segment { start: 0.0, end: info.duration }];
                    self.tracks = info.audio.iter().map(|a| Track { stream: a.stream, name: a.name.clone(), on: true }).collect();
                    self.info = Some(info);
                    self.playback = Some(playback);
                }
                Ok(Err(err)) => {
                    self.loading = None;
                    self.error = Some(err);
                }
                Err(_) => ctx.request_repaint_after(Duration::from_millis(30)),
            }
        }
        if let Some(rx) = &self.strip_rx {
            for (slot, image) in rx.try_iter() {
                if let Some(cell) = self.strip.get_mut(slot) {
                    *cell = Some(ctx.load_texture(format!("kage-cut-strip-{slot}"), image, TextureOptions::LINEAR));
                }
            }
        }
        if let Some(job) = &self.job {
            if let Ok(result) = job.result.try_recv() {
                if let Ok(path) = &result {
                    self.exported = Some(path.clone());
                }
                self.finished = Some(result);
                self.job = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        let now = ctx.input(|i| i.time);
        let Some(p) = &self.playback else { return };
        if let Some(err) = p.error() {
            self.error = Some(err);
        }
        if let Some(frame) = p.take_frame() {
            if video_gl::failed() {
                let (width, height, rgba) = frame.to_rgba(1920);
                let image = ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                match &mut self.fallback {
                    Some(texture) if texture.size() == [width, height] => texture.set(image, TextureOptions::LINEAR),
                    _ => self.fallback = Some(ctx.load_texture("kage-cutter", image, TextureOptions::LINEAR)),
                }
            }
            self.surface.push(frame);
        }
        if p.playing() {
            let wait = p.next_frame_in().unwrap_or(0.008).clamp(0.002, 0.016);
            ctx.request_repaint_after(Duration::from_secs_f64(wait));
        } else if p.awaiting_frame() {
            ctx.request_repaint_after(Duration::from_millis(8));
        }
        if p.playing() && self.drag.is_none() && self.scrub_was_playing.is_none() && now - self.last_skip > 0.25 {
            let position = p.position();
            if self.segment_at(position).is_none() {
                let half = self.frame() / 2.0;
                match self.segments.iter().find(|s| s.start > position - half) {
                    Some(next) => {
                        p.seek(next.start);
                        self.last_skip = now;
                    }
                    None => p.pause(),
                }
            }
        }
        if p.ended() && p.playing() {
            p.pause();
        }
    }

    fn toggle_play(&mut self) {
        let Some(p) = &self.playback else { return };
        if p.playing() {
            p.pause();
            return;
        }
        let position = p.position();
        if self.segment_at(position).is_none() || p.ended() {
            let half = self.frame() / 2.0;
            let target = self.segments.iter().find(|s| s.start > position - half).or(self.segments.first()).map(|s| s.start);
            if let Some(start) = target {
                p.seek(start);
            }
        }
        p.play();
    }

    fn split(&mut self) {
        let at = self.snap(self.position());
        let Some(index) = self.segments.iter().position(|s| at - s.start >= MIN_LENGTH && s.end - at >= MIN_LENGTH) else { return };
        let segment = self.segments[index];
        self.segments[index].end = at;
        self.segments.insert(index + 1, Segment { start: at, end: segment.end });
        self.selected = Some(index + 1);
    }

    fn delete_selected(&mut self) {
        if let Some(index) = self.selected.take() {
            if index < self.segments.len() {
                self.segments.remove(index);
            }
        }
    }

    fn reset(&mut self) {
        let duration = self.duration();
        if duration > 0.0 {
            self.segments = vec![Segment { start: 0.0, end: duration }];
            self.selected = None;
        }
    }

    fn step(&mut self, seconds: f64) {
        let Some(p) = &self.playback else { return };
        p.pause();
        let target = self.snap(p.position() + seconds);
        p.seek(target);
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let pressed = |key: Key| ctx.input(|i| i.key_pressed(key));
        if pressed(Key::Escape) {
            self.closing = true;
        }
        if self.busy() {
            return;
        }
        if pressed(Key::Space) || pressed(Key::K) {
            self.toggle_play();
        }
        if pressed(Key::S) {
            self.split();
        }
        if pressed(Key::Delete) || pressed(Key::Backspace) {
            self.delete_selected();
        }
        let shift = ctx.input(|i| i.modifiers.shift);
        let frame = self.frame();
        if pressed(Key::ArrowLeft) || pressed(Key::Comma) {
            self.step(if shift { -1.0 } else { -frame });
        }
        if pressed(Key::ArrowRight) || pressed(Key::Period) {
            self.step(if shift { 1.0 } else { frame });
        }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        self.poll(ctx);
        self.handle_keys(ctx);
        let now = ctx.input(|i| i.time);
        let screen = ctx.screen_rect();
        let appear = widgets::ease(((now - self.opened_at) as f32 / widgets::dur(0.25)).clamp(0.0, 1.0));
        if appear < 1.0 {
            widgets::animate_frame(ctx);
        }
        egui::Area::new(Id::new("kage_cutter")).order(egui::Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.painter().rect_filled(screen, Rounding::ZERO, Color32::from_rgba_unmultiplied(3, 3, 3, (232.0 * appear) as u8));
            ui.interact(screen, Id::new("kage_cutter_block"), Sense::click());
            ui.multiply_opacity(appear);
            self.layout(ui, screen);
        });
        if self.closing {
            self.strip_cancel.store(true, Ordering::Relaxed);
            if let Some(job) = &self.job {
                job.progress.cancel.store(true, Ordering::Relaxed);
            }
            if let Some(p) = &self.playback {
                p.pause();
            }
        }
        !self.closing
    }

    fn layout(&mut self, ui: &mut Ui, screen: Rect) {
        let panel_width = (screen.width() - 48.0).clamp(460.0, 1320.0);
        let panel_height = (screen.height() - 48.0).clamp(420.0, 1000.0);
        let panel = widgets::snap(ui.painter(), Rect::from_center_size(screen.center(), vec2(panel_width, panel_height)));
        widgets::paint_box(ui.painter(), panel, 26.0, theme::PANEL, Some(theme::LINE_2));
        let left = panel.left() + 24.0;
        let right = panel.right() - 24.0;
        let header = Rect::from_min_max(pos2(left, panel.top() + 14.0), pos2(right, panel.top() + 62.0));
        let footer = Rect::from_min_max(pos2(left, panel.bottom() - 62.0), pos2(right, panel.bottom() - 18.0));
        let timeline = Rect::from_min_max(pos2(left, footer.top() - 108.0), pos2(right, footer.top() - 18.0));
        let transport = Rect::from_min_max(pos2(left, timeline.top() - 50.0), pos2(right, timeline.top() - 10.0));
        let video = Rect::from_min_max(pos2(left, header.bottom() + 6.0), pos2(right, transport.top() - 10.0));
        self.header(ui, header);
        self.paint_video(ui, video);
        self.transport(ui, transport);
        self.timeline(ui, timeline);
        self.footer(ui, footer);
    }

    fn header(&mut self, ui: &mut Ui, rect: Rect) {
        let painter = ui.painter().clone();
        let name = self.path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let clip = Rect::from_min_max(rect.min, pos2(rect.right() - 60.0, rect.bottom()));
        let title = painter.layout_no_wrap(format!("Обрезка · {name}"), FontId::new(17.0, theme::bold()), theme::INK);
        painter.with_clip_rect(clip).galley(painter.round_pos_to_pixels(rect.min + vec2(0.0, 4.0)), title, theme::INK);
        let meta = match &self.info {
            Some(info) => format!("{} · {}×{} · {:.0} к/с · {}", info.codec, info.width, info.height, info.fps, util::format_duration(info.duration)),
            None => "Открываем клип…".to_string(),
        };
        let meta = painter.layout_no_wrap(meta, FontId::new(12.5, egui::FontFamily::Proportional), theme::INK_3);
        painter.with_clip_rect(clip).galley(painter.round_pos_to_pixels(rect.min + vec2(0.0, 27.0)), meta, theme::INK_3);
        let mut buttons = ui.new_child(UiBuilder::new().max_rect(Rect::from_min_max(pos2(rect.right() - 60.0, rect.top()), rect.max)).layout(Layout::right_to_left(Align::Center)));
        if widgets::icon_button(&mut buttons, glyph::CLOSE, "Закрыть (Esc)").clicked() {
            self.closing = true;
        }
    }

    fn paint_video(&mut self, ui: &mut Ui, rect: Rect) {
        let response = ui.interact(rect, Id::new("kage_cutter_video"), Sense::click());
        let painter = ui.painter().clone();
        painter.rect_filled(rect, Rounding::same(18.0), Color32::BLACK);
        let has_frame = self.surface.size().is_some();
        if let Some(size) = self.surface.size() {
            let scale = (rect.width() / size.x).min(rect.height() / size.y);
            let fitted = painter.round_rect_to_pixels(Rect::from_center_size(rect.center(), size * scale));
            let corner = if (fitted.width() - rect.width()).abs() < 2.0 && (fitted.height() - rect.height()).abs() < 2.0 { 18.0 } else { 6.0 };
            match &self.fallback {
                Some(texture) => {
                    let mut shape = RectShape::filled(fitted, Rounding::same(corner), Color32::WHITE);
                    shape.fill_texture_id = texture.id();
                    shape.uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                    painter.add(shape);
                }
                None => self.surface.paint(&painter, fitted, corner, ui.opacity()),
            }
        }
        if let Some(err) = &self.error {
            painter.text(rect.center(), Align2::CENTER_CENTER, err, FontId::new(15.0, theme::medium()), theme::AMBER);
        } else if self.loading.is_some() || (self.playback.is_some() && !has_frame) {
            let t = ui.input(|i| i.time) as f32;
            for k in 0..3 {
                let phase = ((t * 2.2 - k as f32 * 0.25).sin() * 0.5 + 0.5).clamp(0.2, 1.0);
                painter.circle_filled(rect.center() + vec2((k as f32 - 1.0) * 16.0, 0.0), 4.0, widgets::alpha(theme::INK, phase));
            }
            widgets::animate_frame(ui.ctx());
        }
        if self.playback.is_some() && response.clicked() && !self.busy() {
            self.toggle_play();
        }
    }

    fn transport(&mut self, ui: &mut Ui, rect: Rect) {
        let playing = self.playback.as_ref().is_some_and(|p| p.playing());
        let center_y = rect.center().y;
        let play_center = pos2(rect.left() + 18.0, center_y);
        if PlayerView::round_button(ui, play_center, 18.0, if playing { PAUSE } else { glyph::PLAY }, true, Id::new("kc_play"), self.playback.is_some() && !self.busy()) {
            self.toggle_play();
        }
        let time = format!("{} / {}", precise(self.position()), precise(self.duration()));
        ui.painter().text(pos2(play_center.x + 32.0, center_y), Align2::LEFT_CENTER, time, FontId::new(13.0, theme::medium()), theme::INK_2);
        let compact = rect.width() < 820.0;
        let buttons = Rect::from_min_max(pos2(rect.left() + 230.0, rect.top()), rect.max);
        let mut child = ui.new_child(UiBuilder::new().max_rect(buttons).layout(Layout::right_to_left(Align::Center)));
        child.spacing_mut().item_spacing.x = 8.0;
        let enabled = self.playback.is_some() && !self.busy();
        let reset = if compact { widgets::icon_button(&mut child, glyph::REFRESH, "Вернуть весь клип") } else { widgets::button_sm(&mut child, Tone::Ghost, glyph::REFRESH, "Весь клип", enabled).on_hover_text("Вернуть весь клип одним отрезком") };
        if reset.clicked() && enabled {
            self.reset();
        }
        let can_delete = enabled && self.selected.is_some();
        let delete = if compact { widgets::icon_button(&mut child, glyph::DELETE, "Убрать выбранный отрезок (Delete)") } else { widgets::button_sm(&mut child, Tone::Ghost, glyph::DELETE, "Убрать отрезок", can_delete).on_hover_text("Убрать выбранный отрезок (Delete)") };
        if delete.clicked() && can_delete {
            self.delete_selected();
        }
        let split = if compact { widgets::icon_button(&mut child, glyph::CUT, "Разрезать по курсору (S)") } else { widgets::button_sm(&mut child, Tone::Ghost, glyph::CUT, "Разрезать", enabled).on_hover_text("Разрезать по курсору (S)") };
        if split.clicked() && enabled {
            self.split();
        }
    }

    fn timeline(&mut self, ui: &mut Ui, rect: Rect) {
        let duration = self.duration();
        let ruler = Rect::from_min_max(rect.min, pos2(rect.right(), rect.top() + 20.0));
        let strip = Rect::from_min_max(pos2(rect.left(), ruler.bottom() + 6.0), rect.max);
        let span = duration.max(0.001);
        let x_of = move |t: f64| strip.left() + (t / span).clamp(0.0, 1.0) as f32 * strip.width();
        let t_of = move |x: f32| ((x - strip.left()) / strip.width()).clamp(0.0, 1.0) as f64 * span;
        let painter = ui.painter().clone();
        if duration > 0.0 {
            let per_second = strip.width() as f64 / duration;
            let step = [1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0].into_iter().find(|s| s * per_second >= 84.0).unwrap_or(3600.0);
            let mut t = 0.0;
            while t <= duration + 1e-6 {
                let x = x_of(t);
                painter.line_segment([pos2(x, ruler.bottom() - 6.0), pos2(x, ruler.bottom())], Stroke::new(1.0_f32, theme::INK_4));
                if x + 36.0 < strip.right() {
                    painter.text(pos2(x + 7.0, ruler.bottom() - 3.0), Align2::LEFT_BOTTOM, util::format_duration(t), FontId::new(11.0, egui::FontFamily::Proportional), theme::INK_3);
                }
                let minor = step / 5.0;
                for k in 1..5 {
                    let mx = x_of(t + minor * k as f64);
                    if t + minor * k as f64 <= duration {
                        painter.line_segment([pos2(mx, ruler.bottom() - 3.0), pos2(mx, ruler.bottom())], Stroke::new(1.0_f32, theme::white(30)));
                    }
                }
                t += step;
            }
        }
        painter.rect_filled(strip, Rounding::same(10.0), theme::FILL_2);
        let cell_width = strip.width() / STRIP as f32;
        for (i, texture) in self.strip.iter().enumerate() {
            let Some(texture) = texture else { continue };
            let cell = Rect::from_min_size(pos2(strip.left() + i as f32 * cell_width, strip.top()), vec2(cell_width, strip.height()));
            let mut shape = RectShape::filled(cell, side_rounding(10.0, i == 0, i + 1 == STRIP), Color32::from_gray(205));
            shape.fill_texture_id = texture.id();
            shape.uv = cover_uv(texture.size_vec2(), cell);
            painter.add(shape);
        }
        let mut cursor = 0.0;
        let mut gaps = Vec::new();
        for segment in &self.segments {
            if segment.start > cursor {
                gaps.push((cursor, segment.start));
            }
            cursor = cursor.max(segment.end);
        }
        if duration > 0.0 && cursor < duration - 1e-6 {
            gaps.push((cursor, duration));
        }
        if self.segments.is_empty() && duration > 0.0 {
            gaps = vec![(0.0, duration)];
        }
        for (a, b) in gaps {
            let gap = Rect::from_min_max(pos2(x_of(a), strip.top()), pos2(x_of(b), strip.bottom()));
            painter.rect_filled(gap, side_rounding(10.0, a <= 1e-6, b >= duration - 1e-6), Color32::from_black_alpha(195));
        }
        let scrub_id = Id::new("kc_scrub");
        let scrub = ui.interact(rect, scrub_id, Sense::click_and_drag());
        let now = ui.input(|i| i.time);
        let enabled = self.playback.is_some() && !self.busy() && duration > 0.0;
        if enabled {
            if let Some(p) = &self.playback {
                if scrub.drag_started() {
                    self.scrub_was_playing = Some(p.playing());
                    p.pause();
                }
                if scrub.dragged() {
                    if let Some(pointer) = scrub.interact_pointer_pos() {
                        if now - self.last_seek_sent > 0.03 {
                            self.last_seek_sent = now;
                            p.scrub(t_of(pointer.x));
                        }
                    }
                }
                if scrub.drag_stopped() {
                    if let Some(pointer) = scrub.interact_pointer_pos() {
                        p.seek(t_of(pointer.x));
                    }
                    if self.scrub_was_playing.take() == Some(true) {
                        p.play();
                    }
                } else if scrub.clicked() {
                    if let Some(pointer) = scrub.interact_pointer_pos() {
                        let t = t_of(pointer.x);
                        p.seek(t);
                        let half = self.frame() / 2.0;
                        self.selected = self.segments.iter().position(|s| t >= s.start - half && t < s.end - half);
                    }
                }
            }
        }
        let frame = self.frame();
        let mut events = Vec::new();
        for (i, segment) in self.segments.iter().enumerate() {
            let area = Rect::from_min_max(pos2(x_of(segment.start), strip.top()), pos2(x_of(segment.end), strip.bottom()));
            let selected = self.selected == Some(i);
            if selected {
                painter.rect_filled(area, Rounding::same(9.0), widgets::alpha(theme::AMBER, 0.12));
            }
            painter.rect_stroke(area.shrink(1.0), Rounding::same(9.0), Stroke::new(if selected { 2.5_f32 } else { 1.6 }, widgets::alpha(theme::AMBER, if selected { 1.0 } else { 0.8 })));
            for edge in [Edge::Start, Edge::End] {
                let x = if edge == Edge::Start { area.left() } else { area.right() };
                let id = Id::new("kc_handle").with(i).with(edge == Edge::Start);
                let hit = Rect::from_center_size(pos2(x, area.center().y), vec2(16.0, area.height() + 8.0));
                let response = if enabled { ui.interact(hit, id, Sense::drag()).on_hover_cursor(egui::CursorIcon::ResizeHorizontal) } else { ui.interact(hit, id, Sense::hover()) };
                let hover = widgets::tween_bool(ui.ctx(), id.with("h"), response.hovered() || response.dragged(), 0.15);
                let width = 8.0 + 2.0 * hover;
                let handle = if edge == Edge::Start { Rect::from_min_size(pos2(x, area.top()), vec2(width, area.height())) } else { Rect::from_min_size(pos2(x - width, area.top()), vec2(width, area.height())) };
                painter.rect_filled(handle, side_rounding(9.0, edge == Edge::Start, edge == Edge::End), theme::AMBER);
                for k in [-1.0f32, 1.0] {
                    let gx = handle.center().x + k * 1.5;
                    painter.line_segment([pos2(gx, handle.center().y - 7.0), pos2(gx, handle.center().y + 7.0)], Stroke::new(1.0_f32, Color32::from_black_alpha(150)));
                }
                if response.drag_started() {
                    events.push((i, edge, 0, 0.0));
                }
                if response.dragged() {
                    if let Some(pointer) = response.interact_pointer_pos() {
                        events.push((i, edge, 1, t_of(pointer.x)));
                    }
                }
                if response.drag_stopped() {
                    events.push((i, edge, 2, 0.0));
                }
            }
        }
        for (index, edge, kind, t) in events {
            let Some(p) = &self.playback else { break };
            match kind {
                0 => {
                    self.drag = Some(Drag { segment: index, edge, was_playing: p.playing() });
                    self.selected = Some(index);
                    p.pause();
                }
                1 => {
                    let snapped = ((t / frame).round() * frame).clamp(0.0, duration);
                    let previous_end = if index > 0 { self.segments[index - 1].end } else { 0.0 };
                    let next_start = self.segments.get(index + 1).map(|s| s.start).unwrap_or(duration);
                    let segment = &mut self.segments[index];
                    let shown = match edge {
                        Edge::Start => {
                            segment.start = snapped.clamp(previous_end, (segment.end - MIN_LENGTH).max(previous_end));
                            segment.start
                        }
                        Edge::End => {
                            segment.end = snapped.clamp((segment.start + MIN_LENGTH).min(next_start), next_start);
                            (segment.end - frame).max(segment.start)
                        }
                    };
                    if now - self.last_seek_sent > 0.03 {
                        self.last_seek_sent = now;
                        p.scrub(shown);
                    }
                }
                _ => {
                    if let Some(drag) = self.drag.take() {
                        if let Some(segment) = self.segments.get(drag.segment) {
                            p.seek(if drag.edge == Edge::Start { segment.start } else { (segment.end - frame).max(segment.start) });
                        }
                        if drag.was_playing {
                            p.play();
                        }
                    }
                }
            }
        }
        if duration > 0.0 {
            let x = x_of(self.position());
            painter.line_segment([pos2(x, ruler.top() + 6.0), pos2(x, strip.bottom() + 3.0)], Stroke::new(2.0_f32, theme::INK));
            painter.circle_filled(pos2(x, ruler.top() + 6.0), 5.0, theme::INK);
            if let (Some(pointer), true) = (scrub.hover_pos(), self.drag.is_none()) {
                let label = precise(self.snap(t_of(pointer.x)));
                let galley = painter.layout_no_wrap(label, FontId::new(12.0, theme::medium()), theme::ON_LIGHT);
                let bubble = Rect::from_center_size(pos2(pointer.x.clamp(rect.left() + 30.0, rect.right() - 30.0), ruler.top() - 12.0), galley.size() + vec2(14.0, 8.0));
                painter.rect_filled(bubble, Rounding::same(8.0), theme::INK);
                painter.galley(bubble.center() - galley.size() / 2.0, galley, theme::ON_LIGHT);
            }
        }
    }

    fn footer(&mut self, ui: &mut Ui, rect: Rect) {
        let ctx = ui.ctx().clone();
        let mut child = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
        child.spacing_mut().item_spacing.x = 8.0;
        if let Some(job) = &self.job {
            let fraction = job.progress.fraction();
            child.label(widgets::medium(format!("Сохраняем… {:.0} %", fraction * 100.0), 14.0));
            child.add_space(8.0);
            let bar = (rect.width() - 340.0).max(120.0);
            child.allocate_ui(vec2(bar, 8.0), |ui| widgets::progress(ui, fraction, theme::AMBER, 8.0));
            child.add_space(8.0);
            if widgets::button_sm(&mut child, Tone::Ghost, glyph::CLOSE, "Отменить", true).clicked() {
                job.progress.cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        match &self.finished {
            Some(Ok(path)) => {
                let file = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                child.label(widgets::icon(glyph::CHECK, 16.0).color(theme::GOOD));
                child.label(widgets::medium(format!("Сохранено в «{}»: {file}", cut::EXPORT_FOLDER), 14.0));
                let path = path.clone();
                child.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::button_sm(ui, Tone::Light, "", "Готово", true).clicked() {
                        self.closing = true;
                    }
                    if widgets::button_sm(ui, Tone::Ghost, glyph::FOLDER, "Показать в папке", true).clicked() {
                        shell::reveal_file(&path.display().to_string());
                    }
                    if widgets::button_sm(ui, Tone::Ghost, glyph::CUT, "Резать дальше", true).clicked() {
                        self.finished = None;
                    }
                });
                return;
            }
            Some(Err(err)) => {
                let text = err.clone();
                child.label(widgets::icon(glyph::WARNING, 16.0).color(theme::RED));
                child.label(widgets::medium(text, 14.0).color(theme::RED));
                child.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::button_sm(ui, Tone::Ghost, "", "Понятно", true).clicked() {
                        self.finished = None;
                    }
                });
                return;
            }
            None => {}
        }
        let name_width = (rect.width() * 0.3).clamp(170.0, 340.0);
        widgets::text_field(&mut child, egui::TextEdit::singleline(&mut self.name).hint_text("Название файла").desired_width(name_width));
        if !self.tracks.is_empty() {
            child.add_space(10.0);
            child.label(widgets::faint("Звук"));
            for track in &mut self.tracks {
                widgets::chip_toggle(&mut child, &track.name, &mut track.on).on_hover_text(if track.on { "Дорожка попадёт в файл. Нажмите, чтобы убрать" } else { "Дорожка не попадёт в файл. Нажмите, чтобы вернуть" });
            }
        }
        let total = self.total();
        let count = self.segments.len();
        let ready = self.playback.is_some() && count > 0 && total > 0.0 && !self.name.trim().is_empty();
        let mut start = false;
        child.with_layout(Layout::right_to_left(Align::Center), |ui| {
            start = widgets::button_sm(ui, Tone::Light, glyph::SAVE, "Экспорт", ready).clicked() && ready;
            let noun = match (count % 10, count % 100) {
                (1, n) if n != 11 => "отрезок",
                (2..=4, n) if !(12..=14).contains(&n) => "отрезка",
                _ => "отрезков",
            };
            if ui.available_width() > 230.0 {
                ui.label(widgets::faint(format!("Итог {} · {count} {noun}", precise(total))));
            }
        });
        if start {
            self.start_export(&ctx);
        }
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        if let Some(p) = &self.playback {
            p.pause();
        }
        let request = ExportRequest {
            source: self.path.clone(),
            dir: self.export_dir.clone(),
            name: self.name.trim().to_string(),
            segments: self.segments.clone(),
            audio: self.tracks.iter().filter(|t| t.on).map(|t| t.stream).collect(),
        };
        let progress = Arc::new(Progress::default());
        let shared = progress.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        let notify = ctx.clone();
        let spawned = std::thread::Builder::new().name("kage-cut".into()).spawn(move || {
            let result = cut::export(&request, &shared).map_err(|e| format!("{e:#}"));
            if let Err(err) = &result {
                crate::log_warn!("cut failed: {err}");
            }
            let _ = tx.send(result);
            notify.request_repaint();
        });
        match spawned {
            Ok(_) => self.job = Some(Job { progress, result: rx }),
            Err(err) => self.finished = Some(Err(format!("Не удалось запустить экспорт: {err}"))),
        }
    }
}
