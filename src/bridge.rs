//! K400 raw finger frames -> virtual Precision Touchpad reports.
//!
//! Fingers are forwarded as-is, so Windows itself does pointer, tap, two-finger scroll, pinch
//! and the browser swipe animations. On top of that, one finger sliding vertically along the
//! right edge becomes a synthetic two-finger vertical scroll.

use std::sync::Arc;

use crate::config::Config;
use crate::hidpp::Frame;
use crate::usbip::{encode_report, Contact, Server};

// Synthetic contact ids for right-edge scrolling (the K400's own fingers map to 0 and 1).
const EDGE_ID_L: u8 = 2;
const EDGE_ID_R: u8 = 3;

type Point = (u8, i32, i32); // (contact id, x, y)

pub struct Bridge {
    pub cfg: Config,
    server: Arc<Server>,
    pad_w: i32,
    pad_h: i32,
    flip_y: bool,
    active: Vec<Point>, // contacts Windows currently sees as down
    last_hw_ts: Option<u16>,
    last_host_t: f64,
    scan_time: u16,
    edge_pending: bool, // touched down in the edge zone, not yet classified
    edge_active: bool,  // currently emitting a synthetic two-finger scroll
    edge_start: (i32, i32),
    edge_start_id: u8,
    edge_x_l: i32,
    edge_x_r: i32,
}

fn contact_id(finger_id: u8) -> u8 {
    finger_id.wrapping_sub(1) & 0x0F
}

impl Bridge {
    pub fn new(cfg: Config, server: Arc<Server>, pad_w: i32, pad_h: i32, flip_y: bool) -> Self {
        Bridge {
            cfg,
            server,
            pad_w,
            pad_h,
            flip_y,
            active: Vec::new(),
            last_hw_ts: None,
            last_host_t: 0.0,
            scan_time: 0,
            edge_pending: false,
            edge_active: false,
            edge_start: (0, 0),
            edge_start_id: 0,
            edge_x_l: (pad_w / 2 - 360).max(200),
            edge_x_r: (pad_w / 2 + 360).min(pad_w - 200),
        }
    }

    fn map(&self, x: i32, y: i32) -> (i32, i32) {
        let y = if self.flip_y { self.pad_h - 1 - y } else { y };
        (x.clamp(0, self.pad_w), y.clamp(0, self.pad_h))
    }

    /// Scan time in 100 us units, driven by the keyboard's own ~1 ms timestamps.
    fn next_scan_time(&mut self, hw_ts: u16, now: f64) -> u16 {
        match self.last_hw_ts {
            Some(last) if now - self.last_host_t <= 0.5 => {
                let dt_ms = hw_ts.wrapping_sub(last) as u32;
                let ticks = if (1..=500).contains(&dt_ms) {
                    dt_ms * 10
                } else {
                    (((now - self.last_host_t) * 10_000.0) as u32).clamp(1, 5000)
                };
                self.scan_time = self.scan_time.wrapping_add(ticks as u16);
            }
            _ => self.scan_time = ((now * 10_000.0) as u64 & 0xFFFF) as u16,
        }
        self.last_hw_ts = Some(hw_ts);
        self.last_host_t = now;
        self.scan_time
    }

    /// Send one report moving Windows from `self.active` to `next` (lifted contacts get tip=0).
    fn emit(&mut self, next: &[Point], scan_time: u16) {
        let mut contacts: Vec<Contact> = next.iter().map(|&(id, x, y)| Contact { id, x, y, tip: true }).collect();
        for &(id, x, y) in &self.active {
            if !next.iter().any(|p| p.0 == id) {
                contacts.push(Contact { id, x, y, tip: false });
            }
        }
        if !contacts.is_empty() {
            self.server.send_report(&encode_report(&contacts, scan_time));
        }
        self.active = next.to_vec();
    }

    fn release_all(&mut self, scan_time: u16) {
        if !self.active.is_empty() {
            self.emit(&[], scan_time);
        }
        self.edge_pending = false;
        self.edge_active = false;
    }

    fn edge_pair(&self, y: i32) -> [Point; 2] {
        [(EDGE_ID_L, self.edge_x_l, y), (EDGE_ID_R, self.edge_x_r, y)]
    }

    pub fn frame(&mut self, f: &Frame, now: f64) {
        let scan = self.next_scan_time(f.timestamp, now);

        // Sensor-loss frames report (4095, 4095): lift everything instead of teleporting.
        if f.fingers.iter().any(|g| g.x >= self.pad_w || g.y >= self.pad_h) {
            self.release_all(scan);
            return;
        }

        if f.fingers.is_empty() {
            if self.edge_pending {
                // Lifted inside the edge zone without moving: still a tap.
                let (x0, y0) = self.edge_start;
                self.edge_pending = false;
                self.emit(&[(self.edge_start_id, x0, y0)], scan.wrapping_sub(100));
                self.emit(&[], scan);
            } else {
                self.release_all(scan);
            }
            return;
        }

        if f.fingers.len() == 1 && self.cfg.edge_scroll {
            let g = f.fingers[0];
            let cid = contact_id(g.id);
            let (x, y) = self.map(g.x, g.y);

            let idle = self.active.is_empty() && !self.edge_pending && !self.edge_active;
            if idle && x as f64 >= self.pad_w as f64 - self.cfg.edge_scroll_width {
                self.edge_pending = true;
                self.edge_start = (x, y);
                self.edge_start_id = cid;
                return;
            }

            if self.edge_pending {
                let (tx, ty) = (x - self.edge_start.0, y - self.edge_start.1);
                if ((tx * tx + ty * ty) as f64).sqrt() < self.cfg.edge_decide_dist {
                    return;
                }
                self.edge_pending = false;
                if ty.abs() >= tx.abs() {
                    // Vertical: start a two-finger scroll where the finger touched down.
                    self.edge_active = true;
                    self.emit(&self.edge_pair(self.edge_start.1), scan.wrapping_sub(120));
                    self.emit(&self.edge_pair(y), scan);
                } else {
                    // Horizontal: it was a normal pointer move after all.
                    self.emit(&[(cid, self.edge_start.0, self.edge_start.1)], scan.wrapping_sub(120));
                    self.emit(&[(cid, x, y)], scan);
                }
                return;
            }

            if self.edge_active {
                self.emit(&self.edge_pair(y), scan);
                return;
            }
        }

        // A second finger joined an edge gesture: hand over to the real contacts.
        self.edge_pending = false;
        self.edge_active = false;

        let mut next: Vec<Point> = Vec::with_capacity(f.fingers.len());
        for (i, g) in f.fingers.iter().enumerate() {
            let mut cid = contact_id(g.id);
            if next.iter().any(|p| p.0 == cid) {
                cid = i as u8;
            }
            let (x, y) = self.map(g.x, g.y);
            match next.iter_mut().find(|p| p.0 == cid) {
                Some(p) => *p = (cid, x, y),
                None => next.push((cid, x, y)),
            }
        }
        self.emit(&next, scan);
    }

    /// Lift all contacts (pause, reconnect, shutdown).
    pub fn cancel(&mut self) {
        let scan = self.scan_time.wrapping_add(100);
        self.release_all(scan);
        self.last_hw_ts = None;
    }
}
