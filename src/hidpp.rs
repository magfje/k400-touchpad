//! Minimal HID++ 2.0 access to the K400 Plus touchpad behind a Logitech Unifying receiver.

use std::collections::VecDeque;
use std::ffi::CString;
use std::fmt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};

const LOGI_VID: u16 = 0x046D;
const RECEIVER_PIDS: [u16; 2] = [0xC52B, 0xC532]; // Unifying receivers
const SW_ID: u8 = 0x0A; // our software id (device events use 0)
const FEAT_DEVICE_NAME: u16 = 0x0005;
const FEAT_RAW_XY: u16 = 0x6100;
const FEAT_WIRELESS_STATUS: u16 = 0x1D4B;
// setRawReportState flags (see Linux hid-logitech-hidpp.c)
const RAW_ENABLE: u8 = 0x01;
const RAW_ENHANCED: u8 = 0x04;

#[derive(Debug)]
pub enum Error {
    /// The receiver handle failed (unplugged, etc.); the session has to restart.
    Io(String),
    /// The keyboard answered with an error or not at all (asleep / out of range).
    Device(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Io(s) | Error::Device(s) => f.write_str(s),
        }
    }
}

impl From<hidapi::HidError> for Error {
    fn from(e: hidapi::HidError) -> Self {
        Error::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn device_err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Device(msg.into()))
}

#[derive(Clone, Copy, Debug)]
pub struct Finger {
    pub x: i32,
    pub y: i32,
    pub id: u8,
}

#[derive(Debug)]
pub struct Frame {
    /// ~1 ms ticks, wraps at 16 bits.
    pub timestamp: u16,
    /// Only fingers actually touching.
    pub fingers: Vec<Finger>,
}

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // max_fingers and dpi are only logged
pub struct Info {
    pub x_size: i32,
    pub y_size: i32,
    pub max_fingers: u8,
    pub upper_left_origin: bool, // the K400 Plus reports lower-left (0x01)
    pub dpi: u16,
}

/// `p` = the 16 parameter bytes of a 0x6100 rawXY event.
pub fn parse_raw_xy(p: &[u8]) -> Frame {
    let count = (p[15] & 0x0F) as usize;
    let fingers = [&p[2..9], &p[9..16]]
        .into_iter()
        .take(count)
        .filter(|d| d[2] >> 6 != 0)
        .map(|d| Finger {
            x: ((d[0] & 0x3F) as i32) << 8 | d[1] as i32,
            y: ((d[2] & 0x3F) as i32) << 8 | d[3] as i32,
            id: d[6] >> 4,
        })
        .collect();
    Frame { timestamp: u16::from_be_bytes([p[0], p[1]]), fingers }
}

pub struct Touchpad {
    dev: HidDevice,           // long HID++ reports (0x11)
    short: Option<HidDevice>, // short HID++ 1.0 reports (0x10): receiver connect notifications
    pub index: u8,
    raw_feat: u8,
    wireless_feat: Option<u8>,
    pub name: String,
    raw_enabled: bool,
    pending: VecDeque<Vec<u8>>, // unsolicited reports seen while waiting for a reply
}

impl Touchpad {
    pub fn open(api: &mut HidApi) -> Result<Touchpad> {
        api.refresh_devices()?;
        let path = |usage: u16| -> Option<CString> {
            api.device_list()
                .find(|d| {
                    d.vendor_id() == LOGI_VID
                        && RECEIVER_PIDS.contains(&d.product_id())
                        && d.usage_page() == 0xFF00
                        && d.usage() == usage
                })
                .map(|d| d.path().to_owned())
        };
        let long = path(0x0002).ok_or_else(|| Error::Io("no Logitech Unifying receiver found".into()))?;
        let short = path(0x0001);
        let dev = api.open_path(&long)?;
        let short = short.and_then(|p| api.open_path(&p).ok());
        Ok(Touchpad {
            dev,
            short,
            index: 0,
            raw_feat: 0,
            wireless_feat: None,
            name: String::new(),
            raw_enabled: false,
            pending: VecDeque::new(),
        })
    }

    fn read_report(&self, timeout_ms: i32) -> Result<Option<Vec<u8>>> {
        let mut buf = [0u8; 32];
        let n = self.dev.read_timeout(&mut buf, timeout_ms)?;
        Ok((n > 0).then(|| buf[..n].to_vec()))
    }

    fn push_pending(&mut self, r: Vec<u8>) {
        if self.pending.len() >= 64 {
            self.pending.pop_front();
        }
        self.pending.push_back(r);
    }

    fn request(&mut self, idx: u8, feat: u8, func: u8, params: &[u8], timeout: Duration) -> Result<[u8; 16]> {
        let mut pkt = [0u8; 20];
        pkt[..4].copy_from_slice(&[0x11, idx, feat, (func << 4) | SW_ID]);
        pkt[4..4 + params.len()].copy_from_slice(params);
        self.dev.write(&pkt)?;
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            let Some(r) = self.read_report(50)? else { continue };
            if r.len() >= 20 {
                if r[1] == idx && r[2] == 0xFF && r[3] == feat && (r[4] & 0x0F) == SW_ID {
                    return device_err(format!("HID++ error 0x{:02X}", r[5]));
                }
                if r[1] == idx && r[2] == feat && r[3] == pkt[3] {
                    let mut out = [0u8; 16];
                    out.copy_from_slice(&r[4..20]);
                    return Ok(out);
                }
            }
            self.push_pending(r);
        }
        device_err("no answer (keyboard asleep?)")
    }

    fn feature_index(&mut self, idx: u8, feature: u16) -> Result<u8> {
        let r = self.request(idx, 0x00, 0, &feature.to_be_bytes(), Duration::from_secs(1))?;
        if r[0] == 0 {
            return device_err(format!("feature 0x{feature:04X} not supported"));
        }
        Ok(r[0])
    }

    /// Locate the first paired device that has the rawXY touchpad feature.
    pub fn find(&mut self) -> Result<()> {
        for idx in 1..=6 {
            let found = self
                .request(idx, 0x00, 1, &[0, 0, 0x5A], Duration::from_millis(300)) // ping
                .and_then(|_| self.feature_index(idx, FEAT_RAW_XY));
            let feat = match found {
                Ok(f) => f,
                Err(Error::Io(e)) => return Err(Error::Io(e)),
                Err(Error::Device(_)) => continue,
            };
            self.index = idx;
            self.raw_feat = feat;
            self.name = self.read_name(idx);
            self.wireless_feat = self.feature_index(idx, FEAT_WIRELESS_STATUS).ok();
            return Ok(());
        }
        device_err("no touchpad responded (press a key to wake the keyboard)")
    }

    fn read_name(&mut self, idx: u8) -> String {
        let read = |tp: &mut Touchpad| -> Result<String> {
            let f = tp.feature_index(idx, FEAT_DEVICE_NAME)?;
            let n = tp.request(idx, f, 0, &[], Duration::from_secs(1))?[0] as usize;
            let mut name = Vec::new();
            while name.len() < n {
                let chunk = tp.request(idx, f, 1, &[name.len() as u8], Duration::from_secs(1))?;
                name.extend_from_slice(&chunk[..(n - name.len()).min(16)]);
            }
            Ok(String::from_utf8_lossy(&name).trim_end_matches('\0').trim().to_string())
        };
        match read(self) {
            Ok(n) if !n.is_empty() => n,
            _ => "K400".into(),
        }
    }

    /// Touchpad geometry. Right after the keyboard wakes it sometimes answers with garbage,
    /// so implausible values are retried before giving up.
    pub fn info(&mut self) -> Result<Info> {
        let mut last = String::from("no answer");
        for attempt in 0..5 {
            if attempt > 0 {
                sleep(Duration::from_millis(300));
            }
            let r = match self.request(self.index, self.raw_feat, 0, &[], Duration::from_secs(1)) {
                Ok(r) => r,
                Err(Error::Io(e)) => return Err(Error::Io(e)),
                Err(e) => {
                    last = e.to_string();
                    continue;
                }
            };
            let info = Info {
                x_size: (r[0] as i32) << 8 | r[1] as i32,
                y_size: (r[2] as i32) << 8 | r[3] as i32,
                max_fingers: r[7],
                upper_left_origin: r[8] == 0x03,
                dpi: u16::from_be_bytes([r[13], r[14]]),
            };
            let plausible = |v: i32| (500..=16383).contains(&v);
            if plausible(info.x_size) && plausible(info.y_size) {
                return Ok(info);
            }
            last = format!("{info:?}");
        }
        device_err(format!("touchpad did not report a sane size ({last})"))
    }

    pub fn set_raw(&mut self, enable: bool) -> Result<()> {
        let flags = if enable { RAW_ENABLE | RAW_ENHANCED } else { 0 };
        self.request(self.index, self.raw_feat, 2, &[flags], Duration::from_secs(1))?;
        self.raw_enabled = enable;
        Ok(())
    }

    pub fn read(&mut self, timeout_ms: i32) -> Result<Option<Vec<u8>>> {
        if let Some(r) = self.pending.pop_front() {
            return Ok(Some(r));
        }
        self.read_report(timeout_ms)
    }

    /// Ask the receiver to report device (re)connections (HID++ 1.0 register 0x00, 'wireless' flag).
    pub fn enable_receiver_connect_notifications(&mut self) {
        let Some(short) = &self.short else { return };
        if short.write(&[0x10, 0xFF, 0x81, 0x00, 0, 0, 0]).is_err() {
            return;
        }
        let end = Instant::now() + Duration::from_secs(1);
        let mut buf = [0u8; 16];
        while Instant::now() < end {
            let Ok(n) = short.read_timeout(&mut buf, 20) else { return };
            let r = &buf[..n];
            if n >= 7 && r[1] == 0xFF && r[2] == 0x81 && r[3] == 0x00 {
                if r[5] & 0x01 == 0 {
                    let _ = short.write(&[0x10, 0xFF, 0x80, 0x00, r[4], r[5] | 0x01, r[6]]);
                }
                return;
            }
        }
    }

    /// True if the keyboard just (re)connected and raw mode has to be re-applied.
    /// Checks the given long report plus any queued receiver notifications.
    pub fn poll_reconnect(&mut self, r: Option<&[u8]>) -> bool {
        let mut hit = false;
        if let (Some(r), Some(wf)) = (r, self.wireless_feat) {
            // 0x1D4B "please reconfigure me" event
            hit = r.len() >= 4 && r[0] == 0x11 && r[1] == self.index && r[2] == wf && r[3] & 0x0F == 0;
        }
        if let Some(short) = &self.short {
            let mut buf = [0u8; 16];
            while let Ok(n) = short.read_timeout(&mut buf, 0) {
                if n == 0 {
                    break;
                }
                // receiver: device connection, link established
                if n >= 5 && buf[0] == 0x10 && buf[1] == self.index && buf[2] == 0x41 && buf[4] & 0x40 == 0 {
                    hit = true;
                }
            }
        }
        hit
    }

    pub fn is_raw_event(&self, r: &[u8]) -> bool {
        r.len() >= 20 && r[0] == 0x11 && r[1] == self.index && r[2] == self.raw_feat && r[3] == 0x00
    }
}

impl Drop for Touchpad {
    /// Always hand the touchpad back to normal mouse mode.
    fn drop(&mut self) {
        if self.raw_enabled {
            let _ = self.set_raw(false);
        }
    }
}
