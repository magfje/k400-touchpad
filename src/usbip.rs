//! Virtual USB Windows Precision Touchpad served over localhost USB/IP (usbip-win2 client).
//!
//! Emulates a standards-compliant HID Precision Touchpad (5 contacts, scan time, device caps,
//! input mode, selective reporting and Microsoft's default PTPHQA blob), so Windows loads its
//! built-in Precision Touchpad stack: no test signing, no custom driver.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const PORT: u16 = 50400;
const BUS_ID: &str = "1-1";

// USB/IP protocol (usbip-win2 proto.h / proto_op.h)
const VERSION: u16 = 0x0111;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;
const DIR_OUT: u32 = 0;
const DIR_IN: u32 = 1;
const USB_SPEED_FULL: u32 = 2;
const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;

// pid.codes open-source VID
const VID: u16 = 0x1209;
const PID: u16 = 0x4001;
const BCD_DEVICE: u16 = 0x0100;

const RID_TOUCHPAD: u8 = 1;
const RID_MAX_COUNT: u8 = 2;
const RID_PTPHQA: u8 = 3;
const RID_INPUT_MODE: u8 = 4;
const RID_FUNCTION_SWITCH: u8 = 5;
const RID_MOUSE: u8 = 6;

pub const MAX_CONTACTS: usize = 5;
const PAD_TYPE_DISCRETE: u8 = 1; // discrete buttons, like the K400: no clickpad corner dead zones
pub const REPORT_LEN: usize = 30;
pub type Report = [u8; REPORT_LEN];

/// Microsoft's default (uncertified) PTPHQA blob, accepted by Windows 10/11.
static PTPHQA: &[u8; 256] = include_bytes!("ptphqa.bin");

fn le16(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}

fn report_descriptor(max_x: u16, max_y: u16) -> Vec<u8> {
    const PHYS_W: u16 = 300; // 3.00 in
    const PHYS_H: u16 = 185; // 1.85 in
    let [xl, xh] = le16(max_x);
    let [yl, yh] = le16(max_y);
    let [wl, wh] = le16(PHYS_W);
    let [hl, hh] = le16(PHYS_H);
    #[rustfmt::skip]
    let finger = [
        0x05, 0x0D,             // USAGE_PAGE (Digitizers)
        0x09, 0x22,             // USAGE (Finger)
        0xA1, 0x02,             // COLLECTION (Logical)
        0x15, 0x00,             //   LOGICAL_MINIMUM (0)
        0x25, 0x01,             //   LOGICAL_MAXIMUM (1)
        0x09, 0x47,             //   USAGE (Confidence)
        0x09, 0x42,             //   USAGE (Tip Switch)
        0x95, 0x02,             //   REPORT_COUNT (2)
        0x75, 0x01,             //   REPORT_SIZE (1)
        0x81, 0x02,             //   INPUT (Data,Var,Abs)
        0x95, 0x01,             //   REPORT_COUNT (1)
        0x75, 0x04,             //   REPORT_SIZE (4)
        0x25, 0x0F,             //   LOGICAL_MAXIMUM (15)
        0x09, 0x51,             //   USAGE (Contact Identifier)
        0x81, 0x02,             //   INPUT (Data,Var,Abs)
        0x75, 0x01,             //   REPORT_SIZE (1)
        0x95, 0x02,             //   REPORT_COUNT (2)
        0x81, 0x03,             //   INPUT (Cnst,Var,Abs)
        0x05, 0x01,             //   USAGE_PAGE (Generic Desktop)
        0x15, 0x00,             //   LOGICAL_MINIMUM (0)
        0x26, xl, xh,           //   LOGICAL_MAXIMUM (max_x)
        0x75, 0x10,             //   REPORT_SIZE (16)
        0x55, 0x0E,             //   UNIT_EXPONENT (-2)
        0x65, 0x13,             //   UNIT (Inch, EngLinear)
        0x35, 0x00,             //   PHYSICAL_MINIMUM (0)
        0x46, wl, wh,           //   PHYSICAL_MAXIMUM (width)
        0x09, 0x30,             //   USAGE (X)
        0x95, 0x01,             //   REPORT_COUNT (1)
        0x81, 0x02,             //   INPUT (Data,Var,Abs)
        0x26, yl, yh,           //   LOGICAL_MAXIMUM (max_y)
        0x46, hl, hh,           //   PHYSICAL_MAXIMUM (height)
        0x09, 0x31,             //   USAGE (Y)
        0x81, 0x02,             //   INPUT (Data,Var,Abs)
        0xC0,                   // END_COLLECTION
    ];
    let mut d = vec![
        0x05, 0x0D, // USAGE_PAGE (Digitizers)
        0x09, 0x05, // USAGE (Touch Pad)
        0xA1, 0x01, // COLLECTION (Application)
        0x85, RID_TOUCHPAD,
    ];
    for _ in 0..MAX_CONTACTS {
        d.extend_from_slice(&finger);
    }
    #[rustfmt::skip]
    d.extend_from_slice(&[
        // Scan Time (100 us units)
        0x55, 0x0C,                     //   UNIT_EXPONENT (-4)
        0x66, 0x01, 0x10,               //   UNIT (Seconds)
        0x35, 0x00,                     //   PHYSICAL_MINIMUM (0)
        0x47, 0xFF, 0xFF, 0x00, 0x00,   //   PHYSICAL_MAXIMUM (65535)
        0x15, 0x00,                     //   LOGICAL_MINIMUM (0)
        0x27, 0xFF, 0xFF, 0x00, 0x00,   //   LOGICAL_MAXIMUM (65535)
        0x75, 0x10,                     //   REPORT_SIZE (16)
        0x95, 0x01,                     //   REPORT_COUNT (1)
        0x05, 0x0D,                     //   USAGE_PAGE (Digitizers)
        0x09, 0x56,                     //   USAGE (Scan Time)
        0x81, 0x02,                     //   INPUT (Data,Var,Abs)
        0x55, 0x00,                     //   UNIT_EXPONENT (0)
        0x65, 0x00,                     //   UNIT (None)
        0x45, 0x00,                     //   PHYSICAL_MAXIMUM (0)
        // Contact Count
        0x09, 0x54,                     //   USAGE (Contact Count)
        0x25, 0x7F,                     //   LOGICAL_MAXIMUM (127)
        0x95, 0x01,                     //   REPORT_COUNT (1)
        0x75, 0x08,                     //   REPORT_SIZE (8)
        0x81, 0x02,                     //   INPUT (Data,Var,Abs)
        // Buttons 1-3 + 5 bits padding
        0x05, 0x09,                     //   USAGE_PAGE (Button)
        0x09, 0x01, 0x09, 0x02, 0x09, 0x03,
        0x25, 0x01,                     //   LOGICAL_MAXIMUM (1)
        0x75, 0x01,                     //   REPORT_SIZE (1)
        0x95, 0x03,                     //   REPORT_COUNT (3)
        0x81, 0x02,                     //   INPUT (Data,Var,Abs)
        0x95, 0x05,                     //   REPORT_COUNT (5)
        0x81, 0x03,                     //   INPUT (Cnst,Var,Abs)
        // Feature: Contact Count Maximum + Pad Type
        0x05, 0x0D,                     //   USAGE_PAGE (Digitizers)
        0x85, RID_MAX_COUNT,
        0x09, 0x55,                     //   USAGE (Contact Count Maximum)
        0x09, 0x59,                     //   USAGE (Pad Type)
        0x75, 0x04,                     //   REPORT_SIZE (4)
        0x95, 0x02,                     //   REPORT_COUNT (2)
        0x25, 0x0F,                     //   LOGICAL_MAXIMUM (15)
        0xB1, 0x02,                     //   FEATURE (Data,Var,Abs)
        // Feature: PTPHQA certification blob (256 bytes)
        0x06, 0x00, 0xFF,               //   USAGE_PAGE (Vendor 0xFF00)
        0x85, RID_PTPHQA,
        0x09, 0xC5,                     //   USAGE (0xC5)
        0x15, 0x00,                     //   LOGICAL_MINIMUM (0)
        0x26, 0xFF, 0x00,               //   LOGICAL_MAXIMUM (255)
        0x75, 0x08,                     //   REPORT_SIZE (8)
        0x96, 0x00, 0x01,               //   REPORT_COUNT (256)
        0xB1, 0x02,                     //   FEATURE (Data,Var,Abs)
        0xC0,                           // END_COLLECTION

        // Configuration collection
        0x05, 0x0D,                     // USAGE_PAGE (Digitizers)
        0x09, 0x0E,                     // USAGE (Configuration)
        0xA1, 0x01,                     // COLLECTION (Application)
        0x85, RID_INPUT_MODE,
        0x09, 0x22,                     //   USAGE (Finger)
        0xA1, 0x02,                     //   COLLECTION (Logical)
        0x09, 0x52,                     //     USAGE (Input Mode)
        0x15, 0x00,                     //     LOGICAL_MINIMUM (0)
        0x25, 0x0A,                     //     LOGICAL_MAXIMUM (10)
        0x75, 0x08,                     //     REPORT_SIZE (8)
        0x95, 0x01,                     //     REPORT_COUNT (1)
        0xB1, 0x02,                     //     FEATURE (Data,Var,Abs)
        0xC0,                           //   END_COLLECTION
        0x09, 0x22,                     //   USAGE (Finger)
        0xA1, 0x00,                     //   COLLECTION (Physical)
        0x85, RID_FUNCTION_SWITCH,
        0x09, 0x57,                     //     USAGE (Surface Switch)
        0x09, 0x58,                     //     USAGE (Button Switch)
        0x75, 0x01,                     //     REPORT_SIZE (1)
        0x95, 0x02,                     //     REPORT_COUNT (2)
        0x25, 0x01,                     //     LOGICAL_MAXIMUM (1)
        0xB1, 0x02,                     //     FEATURE (Data,Var,Abs)
        0x95, 0x06,                     //     REPORT_COUNT (6)
        0xB1, 0x03,                     //     FEATURE (Cnst,Var,Abs)
        0xC0,                           //   END_COLLECTION
        0xC0,                           // END_COLLECTION

        // Fallback mouse collection
        0x05, 0x01,                     // USAGE_PAGE (Generic Desktop)
        0x09, 0x02,                     // USAGE (Mouse)
        0xA1, 0x01,                     // COLLECTION (Application)
        0x85, RID_MOUSE,
        0x09, 0x01,                     //   USAGE (Pointer)
        0xA1, 0x00,                     //   COLLECTION (Physical)
        0x05, 0x09,                     //     USAGE_PAGE (Button)
        0x19, 0x01,                     //     USAGE_MINIMUM (1)
        0x29, 0x02,                     //     USAGE_MAXIMUM (2)
        0x15, 0x00,                     //     LOGICAL_MINIMUM (0)
        0x25, 0x01,                     //     LOGICAL_MAXIMUM (1)
        0x75, 0x01,                     //     REPORT_SIZE (1)
        0x95, 0x02,                     //     REPORT_COUNT (2)
        0x81, 0x02,                     //     INPUT (Data,Var,Abs)
        0x95, 0x06,                     //     REPORT_COUNT (6)
        0x81, 0x03,                     //     INPUT (Cnst,Var,Abs)
        0x05, 0x01,                     //     USAGE_PAGE (Generic Desktop)
        0x09, 0x30,                     //     USAGE (X)
        0x09, 0x31,                     //     USAGE (Y)
        0x15, 0x81,                     //     LOGICAL_MINIMUM (-127)
        0x25, 0x7F,                     //     LOGICAL_MAXIMUM (127)
        0x75, 0x08,                     //     REPORT_SIZE (8)
        0x95, 0x02,                     //     REPORT_COUNT (2)
        0x81, 0x06,                     //     INPUT (Data,Var,Rel)
        0xC0,                           //   END_COLLECTION
        0xC0,                           // END_COLLECTION
    ]);
    d
}

/// A touchpad contact for one report: (contact id, x, y, finger still touching).
#[derive(Clone, Copy, Debug)]
pub struct Contact {
    pub id: u8,
    pub x: i32,
    pub y: i32,
    pub tip: bool,
}

pub fn encode_report(contacts: &[Contact], scan_time: u16) -> Report {
    let mut out = [0u8; REPORT_LEN];
    out[0] = RID_TOUCHPAD;
    let count = contacts.len().min(MAX_CONTACTS);
    for (i, c) in contacts.iter().take(count).enumerate() {
        let o = 1 + i * 5;
        out[o] = 1 | (c.tip as u8) << 1 | (c.id & 0x0F) << 2; // confidence | tip | id
        out[o + 1..o + 3].copy_from_slice(&le16(c.x.clamp(0, 65535) as u16));
        out[o + 3..o + 5].copy_from_slice(&le16(c.y.clamp(0, 65535) as u16));
    }
    out[26..28].copy_from_slice(&le16(scan_time));
    out[28] = count as u8;
    out
}

fn string_desc(s: &str) -> Vec<u8> {
    let units: Vec<u16> = s.encode_utf16().collect();
    let mut v = vec![(units.len() * 2 + 2) as u8, 0x03];
    units.iter().for_each(|u| v.extend_from_slice(&u.to_le_bytes()));
    v
}

struct Descriptors {
    device: Vec<u8>,
    config: Vec<u8>,
    hid: Vec<u8>,
    report: Vec<u8>,
    strings: [Vec<u8>; 4],
}

impl Descriptors {
    fn new(max_x: u16, max_y: u16) -> Self {
        let report = report_descriptor(max_x, max_y);
        let mut device = vec![18, 0x01, 0x00, 0x02, 0, 0, 0, 64];
        for v in [VID, PID, BCD_DEVICE] {
            device.extend_from_slice(&le16(v));
        }
        device.extend_from_slice(&[1, 2, 3, 1]);
        let mut hid = vec![9, 0x21, 0x11, 0x01, 0x00, 1, 0x22];
        hid.extend_from_slice(&le16(report.len() as u16));
        let mut config = vec![9, 0x02, 34, 0, 1, 1, 0, 0xA0, 50]; // config: 1 interface, bus powered, 100 mA
        config.extend_from_slice(&[9, 0x04, 0, 0, 1, 0x03, 0, 0, 0]); // interface: HID, 1 endpoint
        config.extend_from_slice(&hid);
        config.extend_from_slice(&[7, 0x05, 0x81, 0x03, 64, 0, 4]); // EP1 IN interrupt, 64 B, 4 ms
        Descriptors {
            device,
            config,
            hid,
            report,
            strings: [
                vec![4, 0x03, 0x09, 0x04], // en-US
                string_desc("K400 Virtual"),
                string_desc("K400 Precision Touchpad"),
                string_desc("K400PTP0001"),
            ],
        }
    }
}

fn udev() -> Vec<u8> {
    let mut v = vec![0u8; 256 + 32];
    let path = b"/sys/devices/virtual/k400ptp/1-1";
    v[..path.len()].copy_from_slice(path);
    v[256..256 + BUS_ID.len()].copy_from_slice(BUS_ID.as_bytes());
    for x in [1u32, 1, USB_SPEED_FULL] {
        v.extend_from_slice(&x.to_be_bytes()); // busnum, devnum, speed
    }
    for x in [VID, PID, BCD_DEVICE] {
        v.extend_from_slice(&x.to_be_bytes());
    }
    v.extend_from_slice(&[0, 0, 0, 1, 1, 1]); // class/sub/proto, config value, #configs, #interfaces
    v
}

fn op_header(code: u16, status: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + 312);
    v.extend_from_slice(&VERSION.to_be_bytes());
    v.extend_from_slice(&code.to_be_bytes());
    v.extend_from_slice(&status.to_be_bytes());
    v
}

fn ret_submit(seq: u32, status: i32, data: &[u8], actual_len: Option<u32>) -> Vec<u8> {
    let mut v = Vec::with_capacity(48 + data.len());
    for x in [RET_SUBMIT, seq, 0, 0, 0] {
        v.extend_from_slice(&x.to_be_bytes());
    }
    v.extend_from_slice(&status.to_be_bytes());
    v.extend_from_slice(&actual_len.unwrap_or(data.len() as u32).to_be_bytes());
    v.resize(48, 0); // start_frame, number_of_packets, error_count, padding
    v.extend_from_slice(data);
    v
}

#[derive(Default)]
struct State {
    client: Option<TcpStream>,
    generation: u64,
    pending_in: VecDeque<(u32, usize)>, // interrupt-IN URBs waiting for a report: (seqnum, max length)
    queue: VecDeque<Report>,            // reports waiting for an URB
}

struct Shared {
    desc: Descriptors,
    stop: AtomicBool,
    attached: AtomicBool,
    ptp_ready: AtomicBool,
    input_mode: AtomicU8,
    selective_reporting: AtomicU8,
    state: Mutex<State>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Server {
    shared: Arc<Shared>,
    accept: Mutex<Option<JoinHandle<()>>>,
}

impl Server {
    pub fn start(max_x: u16, max_y: u16) -> io::Result<Server> {
        let listener = bind()?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            desc: Descriptors::new(max_x, max_y),
            stop: AtomicBool::new(false),
            attached: AtomicBool::new(false),
            ptp_ready: AtomicBool::new(false),
            input_mode: AtomicU8::new(0),
            selective_reporting: AtomicU8::new(0x03),
            state: Mutex::new(State::default()),
        });
        let sh = shared.clone();
        let accept = thread::Builder::new().name("usbip-accept".into()).spawn(move || accept_loop(sh, listener))?;
        info!("USB/IP server listening on 127.0.0.1:{PORT}");
        Ok(Server { shared, accept: Mutex::new(Some(accept)) })
    }

    pub fn attached(&self) -> bool {
        self.shared.attached.load(SeqCst)
    }

    /// Windows switched the device into Precision Touchpad mode (input mode 3).
    pub fn ptp_ready(&self) -> bool {
        self.shared.ptp_ready.load(SeqCst)
    }

    pub fn input_mode(&self) -> u8 {
        self.shared.input_mode.load(SeqCst)
    }

    /// Deliver a touchpad input report on EP1 IN (or queue it until Windows polls).
    pub fn send_report(&self, report: &Report) {
        let mut st = self.shared.lock();
        let State { client, pending_in, queue, .. } = &mut *st;
        let Some(conn) = client.as_mut() else { return };
        if let Some((seq, max_len)) = pending_in.pop_front() {
            let _ = conn.write_all(&ret_submit(seq, 0, &report[..REPORT_LEN.min(max_len)], None));
        } else {
            if queue.len() >= 64 {
                queue.pop_front();
            }
            queue.push_back(*report);
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, SeqCst);
        if let Some(c) = self.shared.lock().client.as_ref() {
            let _ = c.shutdown(Shutdown::Both);
        }
        if let Some(h) = self.accept.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn bind() -> io::Result<TcpListener> {
    let mut tries = 0;
    loop {
        match TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(l) => return Ok(l),
            Err(e) if tries < 20 => {
                tries += 1;
                if tries == 1 {
                    warn!("port {PORT} busy ({e}); retrying");
                }
                thread::sleep(Duration::from_millis(250));
            }
            Err(e) => return Err(e),
        }
    }
}

fn accept_loop(sh: Arc<Shared>, listener: TcpListener) {
    while !sh.stop.load(SeqCst) {
        match listener.accept() {
            Ok((conn, _)) => {
                let _ = conn.set_nonblocking(false);
                let _ = conn.set_nodelay(true);
                let sh = sh.clone();
                let _ = thread::Builder::new().name("usbip-client".into()).spawn(move || {
                    if let Err(e) = handle_client(&sh, conn) {
                        if !sh.stop.load(SeqCst) {
                            info!("USB/IP session ended ({e})");
                        }
                    }
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                error!("USB/IP accept failed: {e}");
                break;
            }
        }
    }
}

fn handle_client(sh: &Shared, mut conn: TcpStream) -> io::Result<()> {
    let mut h = [0u8; 8];
    conn.read_exact(&mut h)?;
    match u16::from_be_bytes([h[2], h[3]]) {
        OP_REQ_DEVLIST => {
            let mut r = op_header(OP_REP_DEVLIST, 0);
            r.extend_from_slice(&1u32.to_be_bytes());
            r.extend_from_slice(&udev());
            r.extend_from_slice(&[0x03, 0, 0, 0]); // one HID interface
            return conn.write_all(&r);
        }
        OP_REQ_IMPORT => {}
        code => {
            warn!("unexpected USB/IP op code 0x{code:04X}");
            return Ok(());
        }
    }
    let mut busid = [0u8; 32];
    conn.read_exact(&mut busid)?;
    if busid.split(|&b| b == 0).next() != Some(BUS_ID.as_bytes()) {
        return conn.write_all(&op_header(OP_REP_IMPORT, 1));
    }

    let generation = {
        let mut st = sh.lock();
        if st.client.is_some() {
            // Only one virtual touchpad at a time; usbip-win2 retries dropped devices on its own.
            warn!("refusing a second attach of the virtual touchpad");
            return conn.write_all(&op_header(OP_REP_IMPORT, 1));
        }
        let mut r = op_header(OP_REP_IMPORT, 0);
        r.extend_from_slice(&udev());
        conn.write_all(&r)?;
        info!("Windows attached the virtual touchpad");
        st.generation += 1;
        st.client = Some(conn.try_clone()?);
        st.pending_in.clear();
        st.queue.clear();
        st.generation
    };
    sh.attached.store(true, SeqCst);
    let result = urb_loop(sh, &mut conn);
    let mut st = sh.lock();
    if st.generation == generation {
        st.client = None;
        st.pending_in.clear();
        st.queue.clear();
        sh.attached.store(false, SeqCst);
        sh.ptp_ready.store(false, SeqCst);
    }
    result
}

fn urb_loop(sh: &Shared, conn: &mut TcpStream) -> io::Result<()> {
    while !sh.stop.load(SeqCst) {
        let mut hdr = [0u8; 48];
        conn.read_exact(&mut hdr)?;
        let be = |i: usize| u32::from_be_bytes([hdr[i], hdr[i + 1], hdr[i + 2], hdr[i + 3]]);
        let (cmd, seq, dir, ep) = (be(0), be(4), be(12), be(16));
        match cmd {
            CMD_SUBMIT => {
                let buf_len = (be(24) as i32).max(0) as usize;
                let mut out = vec![0u8; if dir == DIR_OUT { buf_len } else { 0 }];
                conn.read_exact(&mut out)?;
                if ep == 0 {
                    let setup: [u8; 8] = hdr[40..48].try_into().unwrap();
                    let reply = control(sh, seq, dir, &setup, &out, buf_len);
                    let _g = sh.lock();
                    conn.write_all(&reply)?;
                } else if ep == 1 && dir == DIR_IN {
                    let mut st = sh.lock();
                    if let Some(rep) = st.queue.pop_front() {
                        conn.write_all(&ret_submit(seq, 0, &rep[..REPORT_LEN.min(buf_len)], None))?;
                    } else {
                        st.pending_in.push_back((seq, buf_len));
                    }
                } else {
                    let _g = sh.lock();
                    conn.write_all(&ret_submit(seq, EPIPE, &[], None))?;
                }
            }
            CMD_UNLINK => {
                let target = be(20);
                let mut st = sh.lock();
                let before = st.pending_in.len();
                st.pending_in.retain(|&(s, _)| s != target);
                let found = st.pending_in.len() != before;
                let mut p = Vec::with_capacity(48);
                for x in [RET_UNLINK, seq, 0, 0, 0] {
                    p.extend_from_slice(&x.to_be_bytes());
                }
                p.extend_from_slice(&(if found { ECONNRESET } else { 0 }).to_be_bytes());
                p.resize(48, 0);
                conn.write_all(&p)?;
            }
            _ => return Err(io::Error::other(format!("unknown USB/IP command {cmd}"))),
        }
    }
    Ok(())
}

fn control(sh: &Shared, seq: u32, dir: u32, setup: &[u8; 8], out: &[u8], buf_len: usize) -> Vec<u8> {
    let (req_type, req) = ((setup[0] >> 5) & 0x03, setup[1]);
    let w_value = u16::from_le_bytes([setup[2], setup[3]]);
    let w_length = u16::from_le_bytes([setup[6], setup[7]]) as usize;
    let d = &sh.desc;
    let mut status = 0;
    let mut resp: Vec<u8> = Vec::new();
    match (req_type, req) {
        (0, 0x06) => {
            // GET_DESCRIPTOR
            let (ty, idx) = ((w_value >> 8) as u8, (w_value & 0xFF) as usize);
            match ty {
                0x01 => resp = d.device.clone(),
                0x02 => resp = d.config.clone(),
                0x03 if idx < d.strings.len() => resp = d.strings[idx].clone(),
                0x21 => resp = d.hid.clone(),
                0x22 => resp = d.report.clone(),
                _ => status = EPIPE,
            }
        }
        (0, 0x05 | 0x09 | 0x0B | 0x01 | 0x03) => {} // SET_ADDRESS/CONFIGURATION/INTERFACE, CLEAR/SET_FEATURE
        (0, 0x00) => resp = vec![0, 0],             // GET_STATUS
        (0, 0x08) => resp = vec![1],                // GET_CONFIGURATION
        (0, 0x0A) => resp = vec![0],                // GET_INTERFACE
        (1, 0x0A | 0x0B) => {}                      // HID SET_IDLE, SET_PROTOCOL
        (1, 0x01) if w_value >> 8 == 3 => {
            // HID GET_REPORT (feature)
            match (w_value & 0xFF) as u8 {
                RID_MAX_COUNT => resp = vec![RID_MAX_COUNT, PAD_TYPE_DISCRETE << 4 | MAX_CONTACTS as u8],
                RID_PTPHQA => {
                    resp = vec![RID_PTPHQA];
                    resp.extend_from_slice(PTPHQA);
                }
                RID_INPUT_MODE => resp = vec![RID_INPUT_MODE, sh.input_mode.load(SeqCst)],
                RID_FUNCTION_SWITCH => resp = vec![RID_FUNCTION_SWITCH, sh.selective_reporting.load(SeqCst)],
                _ => status = EPIPE,
            }
        }
        (1, 0x09) => {
            // HID SET_REPORT
            let id = (w_value & 0xFF) as u8;
            if id == RID_INPUT_MODE && out.len() >= 2 {
                sh.input_mode.store(out[1], SeqCst);
                info!("Windows set input mode 0x{:02X}", out[1]);
                if out[1] == 0x03 {
                    sh.ptp_ready.store(true, SeqCst);
                }
            } else if id == RID_FUNCTION_SWITCH && out.len() >= 2 {
                sh.selective_reporting.store(out[1], SeqCst);
                info!("Windows set selective reporting 0x{:02X}", out[1]);
            }
        }
        _ => status = EPIPE,
    }
    if dir == DIR_IN {
        let n = if status == 0 { resp.len().min(w_length).min(buf_len) } else { 0 };
        ret_submit(seq, status, &resp[..n], None)
    } else {
        ret_submit(seq, status, &[], Some(if status == 0 { out.len() as u32 } else { 0 }))
    }
}

// ---------------------------------------------------------------------------------------------
// usbip.exe (usbip-win2 client) control

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn exe() -> PathBuf {
    let pf = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    PathBuf::from(pf).join("USBip").join("usbip.exe")
}

/// Run usbip.exe without a console window; returns (exit code, stdout, stderr).
fn run(args: &[&str], timeout: Duration) -> Option<(i32, String, String)> {
    let mut child = Command::new(exe())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| warn!("cannot run usbip.exe: {e}"))
        .ok()?;
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s.code().unwrap_or(-1),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                warn!("usbip {} timed out", args.join(" "));
                let _ = child.kill();
                let _ = child.wait();
                break -1;
            }
        }
    };
    let (mut out, mut err) = (String::new(), String::new());
    if let Some(mut s) = child.stdout.take() {
        let _ = s.read_to_string(&mut out);
    }
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut err);
    }
    Some((code, out, err))
}

/// Virtual USB ports currently holding our device.
fn our_ports() -> Vec<u32> {
    let Some((_, out, _)) = run(&["port"], Duration::from_secs(5)) else { return vec![] };
    let id = format!("{VID:04x}:{PID:04x}");
    let mut ports = Vec::new();
    let mut cur = None;
    for line in out.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Port ") {
            cur = rest.split(':').next().and_then(|n| n.trim().parse().ok());
        } else if line.to_lowercase().contains(&id) {
            if let Some(p) = cur.take() {
                ports.push(p);
            }
        }
    }
    ports
}

/// Attach our server's device to Windows; returns the virtual port number.
pub fn attach() -> Option<u32> {
    let port = PORT.to_string();
    let args = ["-t", &port, "attach", "-r", "127.0.0.1", "-b", BUS_ID, "--once", "--receive-mode", "low-latency", "-t"];
    let (code, out, err) = run(&args, Duration::from_secs(15))?;
    if code != 0 {
        error!("usbip attach failed ({code}): {} {}", out.trim(), err.trim());
        return None;
    }
    out.trim().parse().ok().or_else(|| {
        info!("usbip attach output: {}", out.trim());
        our_ports().first().copied()
    })
}

pub fn detach(port: u32) {
    run(&["detach", "-p", &port.to_string()], Duration::from_secs(5));
}

/// Remove virtual touchpads left behind by a previous run that did not shut down cleanly,
/// and cancel usbip-win2's automatic re-attach attempts for them (they would duplicate the device).
pub fn detach_leftovers() {
    run(&["attach", "--stop-all"], Duration::from_secs(5));
    for p in our_ports() {
        info!("detaching leftover virtual touchpad on port {p}");
        detach(p);
    }
}

