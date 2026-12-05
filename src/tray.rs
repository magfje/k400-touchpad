//! Notification-area icon and menu (plain Win32).

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::SeqCst};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{config_path, log_path, status, APP, APP_NAME};

const CLASS: &str = "K400TouchpadTray";
const WM_TRAY: u32 = WM_APP + 1;
const WM_STATUS: u32 = WM_APP + 2;

const ID_PAUSE: usize = 1;
const ID_STARTUP: usize = 2;
const ID_TOUCHPAD_SETTINGS: usize = 3;
const ID_EDIT: usize = 4;
const ID_LOG: usize = 5;
const ID_QUIT: usize = 6;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "K400 Touchpad";

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static ICONS: OnceLock<(isize, isize)> = OnceLock::new(); // (active, idle) HICONs
static SERVICE: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn hwnd() -> HWND {
    WINDOW.load(SeqCst) as HWND
}

pub fn single_instance() -> bool {
    // SAFETY: plain Win32 call; the handle is intentionally kept for the process lifetime.
    unsafe {
        CreateMutexW(null(), 0, wide(r"Local\K400Touchpad").as_ptr());
        GetLastError() != ERROR_ALREADY_EXISTS
    }
}

/// Ask a running instance to quit (used by `--quit`).
pub fn quit_running_instance() {
    unsafe {
        let h = FindWindowW(wide(CLASS).as_ptr(), null());
        if !h.is_null() {
            PostMessageW(h, WM_COMMAND, ID_QUIT, 0);
        }
    }
}

/// Called from the service thread whenever the status text changes.
pub fn notify_status() {
    let h = hwnd();
    if !h.is_null() {
        unsafe { PostMessageW(h, WM_STATUS, 0, 0) };
    }
}

/// Draw the tray icon: a rounded pad with two finger dots, supersampled for smooth edges.
fn make_icon(size: i32, fill: (u8, u8, u8)) -> HICON {
    let n = size as usize;
    let mut px = vec![0u8; n * n * 4]; // BGRA, premultiplied
    let in_round_rect = |x: f32, y: f32| {
        let (l, t, r, b, rad) = (4.0, 10.0, 60.0, 54.0, 10.0);
        if x < l || x > r || y < t || y > b {
            return false;
        }
        let cx = x.clamp(l + rad, r - rad);
        let cy = y.clamp(t + rad, b - rad);
        (x - cx).powi(2) + (y - cy).powi(2) <= rad * rad
    };
    let in_dot = |x: f32, y: f32| [(22.0, 30.0), (42.0, 30.0)].iter().any(|(cx, cy)| (x - cx).powi(2) + (y - cy).powi(2) <= 36.0);
    const SS: usize = 4;
    let scale = 64.0 / size as f32;
    for py in 0..n {
        for pxi in 0..n {
            let (mut r, mut g, mut b, mut a) = (0f32, 0f32, 0f32, 0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (pxi as f32 + (sx as f32 + 0.5) / SS as f32) * scale;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) * scale;
                    if in_dot(x, y) {
                        (r, g, b, a) = (r + 255.0, g + 255.0, b + 255.0, a + 1.0);
                    } else if in_round_rect(x, y) {
                        (r, g, b, a) = (r + fill.0 as f32, g + fill.1 as f32, b + fill.2 as f32, a + 1.0);
                    }
                }
            }
            let k = (SS * SS) as f32;
            let i = (py * n + pxi) * 4;
            px[i..i + 4].copy_from_slice(&[(b / k) as u8, (g / k) as u8, (r / k) as u8, (a / k * 255.0) as u8]);
        }
    }
    unsafe {
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = size;
        bmi.bmiHeader.biHeight = -size; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let dc = GetDC(null_mut());
        let color = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ReleaseDC(null_mut(), dc);
        if color.is_null() || bits.is_null() {
            return LoadIconW(null_mut(), IDI_APPLICATION);
        }
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u8, px.len());
        let mask_bits = vec![0u8; ((n + 15) / 16 * 2) * n];
        let mask = CreateBitmap(size, size, 1, 1, mask_bits.as_ptr() as *const c_void);
        let ii = ICONINFO { fIcon: 1, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color);
        DeleteObject(mask);
        icon
    }
}

fn notify_data(h: HWND) -> NOTIFYICONDATAW {
    let mut n: NOTIFYICONDATAW = unsafe { zeroed() };
    n.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    n.hWnd = h;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_TIP;
    let (active, idle) = *ICONS.get().unwrap();
    n.hIcon = (if APP.active.load(SeqCst) { active } else { idle }) as HICON;
    let tip: Vec<u16> = format!("{APP_NAME}: {}", status()).encode_utf16().take(127).collect();
    n.szTip[..tip.len()].copy_from_slice(&tip);
    n
}

fn add_icon(h: HWND) {
    let mut n = notify_data(h);
    n.uFlags |= NIF_MESSAGE;
    n.uCallbackMessage = WM_TRAY;
    unsafe { Shell_NotifyIconW(NIM_ADD, &n) };
}

fn startup_command() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    format!("\"{}\"", exe.display())
}

fn startup_enabled() -> bool {
    let mut buf = [0u16; 1024];
    let mut bytes = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(RUN_KEY).as_ptr(),
            wide(RUN_VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    let len = (bytes as usize / 2).saturating_sub(1).min(buf.len());
    r == ERROR_SUCCESS && String::from_utf16_lossy(&buf[..len]).eq_ignore_ascii_case(&startup_command())
}

fn set_startup(on: bool) {
    unsafe {
        if on {
            let v = wide(&startup_command());
            let r = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                wide(RUN_VALUE).as_ptr(),
                REG_SZ,
                v.as_ptr() as *const c_void,
                (v.len() * 2) as u32,
            );
            info!("start with Windows: on ({r})");
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), wide(RUN_VALUE).as_ptr());
            info!("start with Windows: off");
        }
    }
}

fn shell_open(target: &str) -> bool {
    let r = unsafe {
        ShellExecuteW(null_mut(), wide("open").as_ptr(), wide(target).as_ptr(), null(), null(), SW_SHOWNORMAL)
    };
    r as isize > 32
}

fn open_text_file(path: &std::path::Path) {
    let p = path.display().to_string();
    if !shell_open(&p) {
        // .json often has no default app: fall back to Notepad.
        unsafe {
            ShellExecuteW(
                null_mut(),
                wide("open").as_ptr(),
                wide("notepad.exe").as_ptr(),
                wide(&format!("\"{p}\"")).as_ptr(),
                null(),
                SW_SHOWNORMAL,
            )
        };
    }
}

/// Stop the touchpad service and wait for it to hand the touchpad back.
fn stop_service() {
    APP.stop.store(true, SeqCst);
    if let Some(h) = SERVICE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = h.join();
    }
}

fn command(h: HWND, id: usize) {
    match id {
        ID_PAUSE => {
            APP.paused.fetch_xor(true, SeqCst);
        }
        ID_STARTUP => set_startup(!startup_enabled()),
        ID_TOUCHPAD_SETTINGS => {
            shell_open("ms-settings:devices-touchpad");
        }
        ID_EDIT => {
            crate::config::load_or_create(&config_path());
            open_text_file(&config_path());
        }
        ID_LOG => open_text_file(&log_path()),
        ID_QUIT => {
            stop_service();
            let n = notify_data(h);
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &n);
                DestroyWindow(h);
            }
        }
        _ => {}
    }
}

fn show_menu(h: HWND) {
    unsafe {
        let m = CreatePopupMenu();
        let item = |flags: u32, id: usize, text: &str| {
            AppendMenuW(m, flags, id, wide(text).as_ptr());
        };
        let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
        item(MF_STRING | MF_GRAYED, 0, &status());
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        item(MF_STRING | check(APP.paused.load(SeqCst)), ID_PAUSE, "Pause");
        item(MF_STRING | check(startup_enabled()), ID_STARTUP, "Start with Windows");
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        item(MF_STRING, ID_TOUCHPAD_SETTINGS, "Windows touchpad settings");
        item(MF_STRING, ID_EDIT, "Edit settings");
        item(MF_STRING, ID_LOG, "Open log");
        AppendMenuW(m, MF_SEPARATOR, 0, null());
        item(MF_STRING, ID_QUIT, "Quit");

        let mut pt: POINT = zeroed();
        GetCursorPos(&mut pt);
        SetForegroundWindow(h); // so the menu closes when clicking elsewhere
        let cmd = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, 0, h, null());
        PostMessageW(h, WM_NULL, 0, 0);
        DestroyMenu(m);
        if cmd > 0 {
            command(h, cmd as usize);
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let ev = (lp as u32) & 0xFFFF;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                show_menu(h);
            }
            0
        }
        WM_STATUS => {
            let n = notify_data(h);
            Shell_NotifyIconW(NIM_MODIFY, &n);
            0
        }
        WM_COMMAND => {
            command(h, wp & 0xFFFF);
            0
        }
        WM_ENDSESSION => {
            if wp != 0 {
                stop_service(); // logoff/shutdown: hand the touchpad back first
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        m if m != 0 && m == TASKBAR_CREATED.load(SeqCst) => {
            add_icon(h); // Explorer restarted
            0
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

unsafe extern "system" fn console_ctrl(_ctrl: u32) -> BOOL {
    notify_quit();
    1
}

fn notify_quit() {
    let h = hwnd();
    if !h.is_null() {
        unsafe { PostMessageW(h, WM_COMMAND, ID_QUIT, 0) };
    }
}

/// Run the tray until Quit; `service` is joined on the way out.
pub fn run(service: JoinHandle<()>) {
    *SERVICE.lock().unwrap() = Some(service);
    unsafe {
        let inst = GetModuleHandleW(null());
        let class = wide(CLASS);
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = inst;
        wc.lpszClassName = class.as_ptr();
        RegisterClassW(&wc);
        TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), SeqCst);
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            wide(APP_NAME).as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        WINDOW.store(h as isize, SeqCst);
        let size = GetSystemMetrics(SM_CXSMICON).max(16);
        let _ = ICONS.set((make_icon(size, (46, 160, 67)) as isize, make_icon(size, (130, 130, 130)) as isize));
        add_icon(h);
        SetConsoleCtrlHandler(Some(console_ctrl), 1); // Ctrl+C in debug builds quits cleanly

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        WINDOW.store(0, SeqCst);
    }
    stop_service();
}
