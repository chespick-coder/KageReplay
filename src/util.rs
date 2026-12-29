use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use parking_lot::Mutex;
use windows::core::PCWSTR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const APP_NAME: &str = "Kage Replay";
pub const APP_ID: &str = "KageReplay";

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub struct WideString(Vec<u16>);

impl WideString {
    pub fn new(text: &str) -> Self {
        Self(wide(text))
    }

    pub fn pcwstr(&self) -> PCWSTR {
        PCWSTR(self.0.as_ptr())
    }
}

pub struct MmThreadTask(windows::Win32::Foundation::HANDLE);

impl MmThreadTask {
    pub fn join(task: &str) -> Self {
        let name = WideString::new(task);
        let mut index = 0u32;
        let handle = unsafe { windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(name.pcwstr(), &mut index) }.unwrap_or_default();
        Self(handle)
    }
}

impl Drop for MmThreadTask {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.0);
            }
        }
    }
}

pub fn from_wide(buffer: &[u16]) -> String {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..len])
}

pub unsafe fn from_pwstr(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

fn qpc_frequency() -> i64 {
    static FREQUENCY: OnceLock<i64> = OnceLock::new();
    *FREQUENCY.get_or_init(|| {
        let mut value = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut value);
        }
        value.max(1)
    })
}

pub fn qpc_now() -> i64 {
    let mut value = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut value);
    }
    value
}

pub fn qpc_to_hns(qpc: i64) -> i64 {
    let freq = qpc_frequency() as i128;
    ((qpc as i128) * 10_000_000 / freq) as i64
}

pub fn now_hns() -> i64 {
    qpc_to_hns(qpc_now())
}

#[cfg(feature = "selftest")]
pub static SANDBOX: OnceLock<PathBuf> = OnceLock::new();

#[cfg(feature = "selftest")]
pub fn sandboxed() -> bool {
    SANDBOX.get().is_some()
}

#[cfg(not(feature = "selftest"))]
pub const fn sandboxed() -> bool {
    false
}

pub fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let dir = base.join(APP_ID);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn local_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join(APP_ID);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn default_videos_dir() -> PathBuf {
    use windows::Win32::UI::Shell::{FOLDERID_Videos, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) {
            let text = from_pwstr(path.0);
            windows::Win32::System::Com::CoTaskMemFree(Some(path.0 as *const _));
            if !text.is_empty() {
                return PathBuf::from(text);
            }
        }
    }
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    profile.join("Videos")
}

pub fn default_disk_buffer_dir() -> PathBuf {
    local_data_dir().join("buffer")
}

pub fn same_dir(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(a) == norm(b)
}

struct Logger {
    tag: String,
    dir: PathBuf,
    file: Option<File>,
    repeats: RepeatFilter,
}

const REPEAT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
const REPEAT_BURST: u64 = 5;
const REPEAT_NOTE_EVERY: u64 = 500;
const REPEAT_TEMPLATES: usize = 256;

struct RepeatEntry {
    window_start: std::time::Instant,
    seen: u64,
    hidden: u64,
    sample: String,
}

#[derive(Default)]
struct RepeatFilter {
    entries: std::collections::HashMap<String, RepeatEntry>,
}

fn line_template(line: &str) -> String {
    let mut template = String::with_capacity(line.len());
    let mut in_number = false;
    for c in line.chars() {
        if c.is_ascii_digit() {
            if !in_number {
                template.push('#');
            }
            in_number = true;
        } else {
            template.push(c);
            in_number = false;
        }
    }
    template
}

fn repeat_note(hidden: u64, sample: &str) -> String {
    let short: String = sample.chars().take(160).collect();
    tf!("(скрыто похожих строк: {hidden}, последняя: {short})", "(similar lines hidden: {hidden}, last: {short})")
}

impl RepeatFilter {
    fn admit(&mut self, line: &str, now: std::time::Instant) -> (bool, Vec<String>) {
        let mut notes = Vec::new();
        if self.entries.len() >= REPEAT_TEMPLATES {
            self.entries.retain(|_, entry| {
                let alive = now.duration_since(entry.window_start) < REPEAT_WINDOW;
                if !alive && entry.hidden > 0 {
                    notes.push(repeat_note(entry.hidden, &entry.sample));
                }
                alive
            });
        }
        let entry = self.entries.entry(line_template(line)).or_insert_with(|| RepeatEntry { window_start: now, seen: 0, hidden: 0, sample: String::new() });
        if now.duration_since(entry.window_start) >= REPEAT_WINDOW {
            if entry.hidden > 0 {
                notes.push(repeat_note(entry.hidden, &entry.sample));
            }
            entry.window_start = now;
            entry.seen = 0;
            entry.hidden = 0;
        }
        entry.seen += 1;
        if entry.seen <= REPEAT_BURST {
            return (true, notes);
        }
        entry.hidden += 1;
        entry.sample = line.to_string();
        if entry.hidden >= REPEAT_NOTE_EVERY {
            notes.push(repeat_note(std::mem::take(&mut entry.hidden), &entry.sample));
        }
        (false, notes)
    }

    fn drain(&mut self) -> Vec<String> {
        let notes = self.entries.values().filter(|e| e.hidden > 0).map(|e| repeat_note(e.hidden, &e.sample)).collect();
        self.entries.clear();
        notes
    }
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

fn configured_log_dir() -> PathBuf {
    crate::config::AppConfig::load().general.cache_dir().join("logs")
}

fn open_log(dir: &std::path::Path, tag: &str) -> Option<File> {
    let _ = std::fs::create_dir_all(dir);
    let path = dir.join(format!("{tag}.log"));
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 4 * 1024 * 1024 {
            let _ = std::fs::rename(&path, dir.join(format!("{tag}.old.log")));
        }
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

fn move_logs(from: &std::path::Path, to: &std::path::Path) {
    if same_dir(from, to) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(from) else { return };
    let _ = std::fs::create_dir_all(to);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| !e.eq_ignore_ascii_case("log")) {
            continue;
        }
        let Some(name) = path.file_name() else { continue };
        let target = to.join(name);
        if target.exists() {
            if let (Ok(old), Ok(mut new)) = (std::fs::read(&path), OpenOptions::new().append(true).open(&target)) {
                let _ = new.write_all(&old);
                let _ = std::fs::remove_file(&path);
            }
        } else if std::fs::rename(&path, &target).is_err() && std::fs::copy(&path, &target).is_ok() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

pub fn log_dir() -> PathBuf {
    LOGGER.get().map(|l| l.lock().dir.clone()).unwrap_or_else(configured_log_dir)
}

pub fn init_logging(tag: &str) {
    let dir = configured_log_dir();
    let legacy = local_data_dir().join("logs");
    if !same_dir(&legacy, &dir) && legacy.join(format!("{tag}.log")).exists() {
        let _ = std::fs::create_dir_all(&dir);
        for name in [format!("{tag}.log"), format!("{tag}.old.log")] {
            let from = legacy.join(&name);
            if from.exists() {
                let target = dir.join(&name);
                if target.exists() {
                    if let (Ok(old), Ok(mut new)) = (std::fs::read(&from), OpenOptions::new().append(true).open(&target)) {
                        let _ = new.write_all(&old);
                        let _ = std::fs::remove_file(&from);
                    }
                } else if std::fs::rename(&from, &target).is_err() && std::fs::copy(&from, &target).is_ok() {
                    let _ = std::fs::remove_file(&from);
                }
            }
        }
    }
    let mut file = open_log(&dir, tag);
    if let Some(file) = file.as_mut() {
        for line in EARLY_LINES.lock().drain(..) {
            let _ = file.write_all(line.as_bytes());
        }
        let _ = file.flush();
    }
    let _ = LOGGER.set(Mutex::new(Logger { tag: tag.to_string(), dir, file, repeats: RepeatFilter::default() }));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        flush_log();
        log_line("PANIC", &format!("{info}"));
        default_hook(info);
    }));
}

pub fn set_log_dir(dir: PathBuf) {
    let Some(lock) = LOGGER.get() else { return };
    let mut logger = lock.lock();
    if same_dir(&logger.dir, &dir) {
        return;
    }
    logger.file = None;
    move_logs(&logger.dir, &dir);
    logger.file = open_log(&dir, &logger.tag);
    logger.dir = dir;
}

static EARLY_LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn flush_log() {
    let Some(lock) = LOGGER.get() else { return };
    let mut logger = lock.lock();
    let notes = logger.repeats.drain();
    if notes.is_empty() {
        return;
    }
    let stamp = timestamp_string();
    if let Some(file) = logger.file.as_mut() {
        for note in notes {
            let _ = file.write_all(format!("[{stamp}] {note}
").as_bytes());
        }
        let _ = file.flush();
    }
}

pub fn log_line(level: &str, message: &str) {
    let stamp = timestamp_string();
    let line = format!("[{stamp}] {level} {message}\n");
    match LOGGER.get() {
        Some(lock) => {
            let mut logger = lock.lock();
            let (write, notes) = logger.repeats.admit(&format!("{level} {message}"), std::time::Instant::now());
            if let Some(file) = logger.file.as_mut() {
                for note in &notes {
                    let _ = file.write_all(format!("[{stamp}] {note}
").as_bytes());
                }
                if write {
                    let _ = file.write_all(line.as_bytes());
                }
                if write || !notes.is_empty() {
                    let _ = file.flush();
                }
            }
        }
        None => {
            let mut early = EARLY_LINES.lock();
            if early.len() < 200 {
                early.push(line.clone());
            }
        }
    }
    if cfg!(debug_assertions) {
        eprint!("{line}");
    }
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => { $crate::util::log_line("INFO", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => { $crate::util::log_line("WARN", &format!($($arg)*)) };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => { $crate::util::log_line("ERROR", &format!($($arg)*)) };
}

pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    pub millis: u16,
}

pub fn local_time() -> LocalTime {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    LocalTime {
        year: st.wYear,
        month: st.wMonth,
        day: st.wDay,
        hour: st.wHour,
        minute: st.wMinute,
        second: st.wSecond,
        millis: st.wMilliseconds,
    }
}

pub fn timestamp_string() -> String {
    let t = local_time();
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.year, t.month, t.day, t.hour, t.minute, t.second, t.millis
    )
}

pub fn file_stamp() -> String {
    let t = local_time();
    format!("{:04}-{:02}-{:02} {:02}-{:02}-{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second)
}

pub fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control() { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').trim();
    if trimmed.is_empty() {
        return "Clip".to_string();
    }
    let name: String = trimmed.chars().take(80).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    let base = name.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let reserved = matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (base.len() == 4 && (base.starts_with("COM") || base.starts_with("LPT")) && base.as_bytes()[3].is_ascii_digit());
    if reserved {
        format!("{name}_")
    } else {
        name
    }
}

pub fn unique_path(dir: &std::path::Path, stem: &str, ext: &str) -> PathBuf {
    let mut candidate = dir.join(format!("{stem}.{ext}"));
    let mut index = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{stem} ({index}).{ext}"));
        index += 1;
    }
    candidate
}

pub fn format_bytes(bytes: u64) -> String {
    let value = bytes as f64;
    if value >= 1024.0 * 1024.0 * 1024.0 {
        tf!("{:.2} ГБ", "{:.2} GB", value / (1024.0 * 1024.0 * 1024.0))
    } else if value >= 1024.0 * 1024.0 {
        tf!("{:.1} МБ", "{:.1} MB", value / (1024.0 * 1024.0))
    } else if value >= 1024.0 {
        tf!("{:.0} КБ", "{:.0} KB", value / 1024.0)
    } else {
        tf!("{bytes} Б", "{bytes} B")
    }
}

pub fn format_duration(seconds: f64) -> String {
    let total = (seconds.max(0.0) + 0.001).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub struct QuitSignal(windows::Win32::Foundation::HANDLE);

unsafe impl Send for QuitSignal {}
unsafe impl Sync for QuitSignal {}

impl QuitSignal {
    pub fn open() -> Option<Self> {
        let name = WideString::new("Local\\KageReplay.Quit");
        unsafe { windows::Win32::System::Threading::CreateEventW(None, true, false, name.pcwstr()).ok().map(QuitSignal) }
    }

    pub fn raise(&self) {
        unsafe {
            let _ = windows::Win32::System::Threading::SetEvent(self.0);
        }
    }

    pub fn clear(&self) {
        unsafe {
            let _ = windows::Win32::System::Threading::ResetEvent(self.0);
        }
    }

    pub fn raised(&self) -> bool {
        unsafe { windows::Win32::System::Threading::WaitForSingleObject(self.0, 0) == windows::Win32::Foundation::WAIT_OBJECT_0 }
    }
}

impl Drop for QuitSignal {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub fn file_local_time(time: std::time::SystemTime) -> Option<windows::Win32::Foundation::SYSTEMTIME> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let since = time.duration_since(std::time::SystemTime::UNIX_EPOCH).ok()?;
    let ticks = since.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return None;
        }
    }
    Some(local)
}

pub fn day_number(year: u16, month: u16, day: u16) -> i32 {
    let (year, month, day) = (year as i32 - (month <= 2) as i32, month as i32, day as i32);
    year * 365 + year / 4 - year / 100 + year / 400 + (153 * ((month + 9) % 12) + 2) / 5 + day
}

pub fn local_stamp(time: std::time::SystemTime) -> String {
    let Some(local) = file_local_time(time) else { return String::new() };
    format!("{:02}.{:02}.{} {:02}:{:02}", local.wDay, local.wMonth, local.wYear, local.wHour, local.wMinute)
}

#[cfg(test)]
mod tests {
    use super::{format_duration, RepeatFilter, REPEAT_BURST, REPEAT_NOTE_EVERY, REPEAT_WINDOW};
    use std::time::{Duration, Instant};

    #[test]
    fn repeated_lines_are_folded() {
        let start = Instant::now();
        let mut filter = RepeatFilter::default();
        for i in 0..REPEAT_BURST {
            assert_eq!(filter.admit(&format!("WARN frame {i} lost"), start), (true, vec![]));
        }
        assert!(!filter.admit("WARN frame 99 lost", start).0);
        assert!(filter.admit("INFO other", start).0);
        let (write, notes) = filter.admit("WARN frame 1 lost", start + REPEAT_WINDOW);
        assert!(write);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains(t!("скрыто похожих строк: 1,", "similar lines hidden: 1,")));
    }

    #[test]
    fn alternating_storm_is_folded() {
        let start = Instant::now();
        let mut filter = RepeatFilter::default();
        let mut written = 0;
        let mut noted = 0;
        for i in 0..2000u64 {
            let at = start + Duration::from_millis(i);
            for line in [format!("WARN AcquireNextFrame failed 0x887A0026 at {i}"), format!("INFO desktop duplication started {i}")] {
                let (write, notes) = filter.admit(&line, at);
                written += write as u64;
                noted += notes.len();
            }
        }
        assert_eq!(written, REPEAT_BURST * 2);
        assert_eq!(noted as u64, (2000 - REPEAT_BURST) / REPEAT_NOTE_EVERY * 2);
        let rest = filter.drain();
        assert_eq!(rest.len(), 2);
        assert!(filter.drain().is_empty());
    }

    #[test]
    fn durations_drop_fractions() {
        assert_eq!(format_duration(180.6), "3:00");
        assert_eq!(format_duration(179.9999999), "3:00");
        assert_eq!(format_duration(179.4), "2:59");
        assert_eq!(format_duration(3725.0), "1:02:05");
    }
}
