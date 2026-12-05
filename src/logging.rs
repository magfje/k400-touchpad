//! Tiny file logger: `k400ptp.log` next to the exe, rotated to `.log.1` at 256 KB.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::SYSTEMTIME;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;

const MAX_BYTES: u64 = 256_000;

struct Log {
    path: PathBuf,
    file: Option<File>,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);

fn open(path: &Path) -> Option<File> {
    OpenOptions::new().create(true).append(true).open(path).ok()
}

pub fn init(path: PathBuf) {
    let file = open(&path);
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(Log { path, file });
}

fn timestamp() -> String {
    // SAFETY: GetLocalTime only writes the provided struct.
    let t: SYSTEMTIME = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

pub fn write(level: &str, args: std::fmt::Arguments) {
    let line = format!("{} {level} {args}\n", timestamp());
    #[cfg(debug_assertions)]
    eprint!("{line}");
    let mut guard = LOG.lock().unwrap_or_else(|e| e.into_inner());
    let Some(log) = guard.as_mut() else { return };
    let too_big = log
        .file
        .as_ref()
        .and_then(|f| f.metadata().ok())
        .is_some_and(|m| m.len() > MAX_BYTES);
    if too_big {
        log.file = None;
        let old = log.path.with_extension("log.1");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(&log.path, &old);
        log.file = open(&log.path);
    }
    if let Some(f) = log.file.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
}

macro_rules! info {
    ($($a:tt)*) => { $crate::logging::write("INFO", format_args!($($a)*)) };
}
macro_rules! warn {
    ($($a:tt)*) => { $crate::logging::write("WARNING", format_args!($($a)*)) };
}
macro_rules! error {
    ($($a:tt)*) => { $crate::logging::write("ERROR", format_args!($($a)*)) };
}
