//! K400 Touchpad: Windows Precision Touchpad gestures for the Logitech K400 Plus.
//!
//! Reads raw finger positions from the keyboard over HID++ and replays them through a virtual
//! USB Precision Touchpad (localhost USB/IP via usbip-win2), so Windows handles all gestures natively.
//!
//! `k400ptp.exe`         run (tray icon)
//! `k400ptp.exe --quit`  stop the running instance cleanly

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[macro_use]
mod logging;
mod bridge;
mod config;
mod hidpp;
mod tray;
mod usbip;

use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use hidapi::HidApi;

use bridge::Bridge;
use hidpp::Touchpad;

pub const APP_NAME: &str = "K400 Touchpad";

pub struct App {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    pub active: AtomicBool,
    pub status: Mutex<String>,
}

pub static APP: App = App {
    stop: AtomicBool::new(false),
    paused: AtomicBool::new(false),
    active: AtomicBool::new(false),
    status: Mutex::new(String::new()),
};

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn log_path() -> PathBuf {
    app_dir().join("k400ptp.log")
}

pub fn status() -> String {
    APP.status.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_status(s: &str, active: bool) {
    let mut cur = APP.status.lock().unwrap_or_else(|e| e.into_inner());
    if *cur == s && APP.active.load(SeqCst) == active {
        return;
    }
    *cur = s.to_string();
    drop(cur);
    APP.active.store(active, SeqCst);
    info!("{s}");
    tray::notify_status();
}

fn stopping() -> bool {
    APP.stop.load(SeqCst)
}

/// Sleep up to `d`; returns true if the app is shutting down.
fn wait(d: Duration) -> bool {
    let end = Instant::now() + d;
    while Instant::now() < end {
        if stopping() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    stopping()
}

fn mono_secs() -> f64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

struct DetachOnDrop(u32);

impl Drop for DetachOnDrop {
    fn drop(&mut self) {
        usbip::detach(self.0);
        info!("virtual touchpad detached");
    }
}

fn session(api: &mut HidApi) -> Result<(), String> {
    let receiver_err = |e: hidpp::Error| format!("Receiver unavailable ({e})");
    let mut tp = Touchpad::open(api).map_err(receiver_err)?;

    set_status("Waiting for keyboard (press a key)", false);
    loop {
        if stopping() {
            return Ok(());
        }
        match tp.find() {
            Ok(()) => break,
            Err(e @ hidpp::Error::Io(_)) => return Err(receiver_err(e)),
            Err(hidpp::Error::Device(_)) => {
                if wait(Duration::from_secs(3)) {
                    return Ok(());
                }
            }
        }
    }
    let info = tp.info().map_err(|e| e.to_string())?;
    info!("found {} at index {}: {:?}", tp.name, tp.index, info);
    tp.enable_receiver_connect_notifications();

    if !usbip::exe().exists() {
        return Err(format!("usbip-win2 is not installed ({} missing)", usbip::exe().display()));
    }
    usbip::detach_leftovers();
    let server = Arc::new(
        usbip::Server::start(info.x_size as u16, info.y_size as u16)
            .map_err(|e| format!("Cannot start USB/IP server ({e})"))?,
    );
    set_status("Attaching virtual touchpad", false);
    let port = usbip::attach().ok_or("Attaching the virtual touchpad failed (see log)")?;
    let _detach = DetachOnDrop(port); // dropped before `server`, while it can still answer
    let deadline = Instant::now() + Duration::from_secs(8);
    while !server.ptp_ready() {
        if Instant::now() > deadline {
            return Err(format!(
                "Windows did not enable Precision Touchpad mode (input mode 0x{:02X})",
                server.input_mode()
            ));
        }
        if wait(Duration::from_millis(50)) {
            return Ok(());
        }
    }
    info!("virtual Precision Touchpad ready on USB/IP port {port}");

    let cfg_path = config_path();
    let mut bridge = Bridge::new(
        config::load_or_create(&cfg_path),
        server.clone(),
        info.x_size,
        info.y_size,
        !info.upper_left_origin,
    );
    let mut cfg_mtime = mtime(&cfg_path);
    let mut cfg_checked = Instant::now();
    let mut rearm_at = Some(Instant::now());
    let mut applied_pause = false;

    while !stopping() {
        if cfg_checked.elapsed() >= Duration::from_millis(500) {
            cfg_checked = Instant::now();
            let m = mtime(&cfg_path);
            if m != cfg_mtime {
                cfg_mtime = m;
                if let Some(c) = config::load(&cfg_path) {
                    info!("settings reloaded: {c:?}");
                    bridge.cfg = c;
                }
            }
        }

        let paused = APP.paused.load(SeqCst);
        if paused != applied_pause {
            applied_pause = paused;
            bridge.cancel();
            if paused {
                let _ = tp.set_raw(false);
                rearm_at = None;
                set_status("Paused (normal touchpad)", false);
            } else {
                rearm_at = Some(Instant::now());
            }
        }

        if !server.attached() {
            warn!("virtual touchpad went away; re-attaching");
            bridge.cancel();
            usbip::detach_leftovers();
            return Ok(());
        }

        let r = tp.read(50).map_err(receiver_err)?;
        let now = Instant::now();
        if tp.poll_reconnect(r.as_deref()) && !applied_pause {
            info!("keyboard reconnected; re-enabling raw mode");
            bridge.cancel();
            rearm_at = Some(now + Duration::from_millis(200));
        }
        if let Some(r) = &r {
            if !applied_pause && tp.is_raw_event(r) {
                bridge.frame(&hidpp::parse_raw_xy(&r[4..20]), mono_secs());
            }
        }

        if rearm_at.is_some_and(|t| now >= t) {
            match tp.set_raw(true) {
                Ok(()) => {
                    rearm_at = None;
                    set_status(&format!("Active: {}", tp.name), true);
                }
                Err(e @ hidpp::Error::Io(_)) => return Err(receiver_err(e)),
                Err(hidpp::Error::Device(e)) => {
                    // Asleep: the reconnect notification re-arms it; this is only a fallback.
                    if APP.active.load(SeqCst) || !status().starts_with("Keyboard asleep") {
                        info!("enabling raw mode failed: {e}"); // once per sleep, not every retry
                    }
                    rearm_at = Some(now + Duration::from_secs(2));
                    set_status("Keyboard asleep: touch the pad or press a key", false);
                }
            }
        }
    }
    bridge.cancel();
    Ok(())
}

fn service() {
    let mut api = loop {
        match HidApi::new() {
            Ok(api) => break api,
            Err(e) => {
                set_status(&format!("HID unavailable ({e})"), false);
                if wait(Duration::from_secs(5)) {
                    return;
                }
            }
        }
    };
    while !stopping() {
        match panic::catch_unwind(AssertUnwindSafe(|| session(&mut api))) {
            Ok(Ok(())) => {}
            Ok(Err(e)) => set_status(&e, false),
            Err(_) => set_status("Error (see log)", false),
        }
        if wait(Duration::from_secs(2)) {
            break;
        }
    }
}

fn main() {
    if std::env::args().any(|a| a == "--quit") {
        tray::quit_running_instance();
        return;
    }
    logging::init(log_path());
    panic::set_hook(Box::new(|p| error!("panic: {p}")));
    if !tray::single_instance() {
        warn!("already running");
        return;
    }
    info!("{APP_NAME} {} starting", env!("CARGO_PKG_VERSION"));
    config::load_or_create(&config_path()); // create config.json with defaults on first run
    *APP.status.lock().unwrap() = "Starting".into();
    let svc = thread::Builder::new().name("touchpad".into()).spawn(service).expect("spawn service thread");
    tray::run(svc);
    info!("stopped");
}
