# k400-touchpad

The Logitech K400 Plus is a great couch keyboard, except the trackpad feels pretty bad on Windows. Out of the box Windows just sees a basic mouse, so you miss out on proper laptop-style gestures.

This little tray app tricks Windows into seeing the K400 Plus as a real **Windows Precision Touchpad**. That gives you smooth two-finger scrolling (vertical and horizontal), pinch-to-zoom, the browser swipe back/forward drag animation, and all the built-in Windows touchpad settings. It also adds one-finger scrolling along the right edge, which is handy on a small pad.

One hardware limit: the K400 sensor only tracks up to two fingers, so 3- and 4-finger gestures aren't possible.

## How it works

Even though the K400 presents itself as a mouse, the pad actually knows raw finger coordinates. Logitech's HID++ protocol exposes a raw touchpad mode (feature `0x6100`) that streams finger positions instead of mouse movement.

`k400ptp.exe` puts the keyboard into raw mode over the Unifying receiver, spins up a tiny USB/IP server on `localhost` pretending to be a USB Precision Touchpad, and attaches it through [usbip-win2](https://github.com/vadimgrn/usbip-win2). From there Windows loads its own built-in Precision Touchpad driver and handles all the pointer math, scrolling, inertia, and gestures natively.

```
K400 Plus ──(HID++ raw XY)──> k400ptp.exe ──(localhost USB/IP)──> usbip-win2
                                                                       │
                      Windows Precision Touchpad driver <── virtual USB touchpad
```

It automatically re-enables raw mode when the keyboard wakes up from sleep, and switches the pad back to normal mouse mode when you quit.

## Setup

1. Install [usbip-win2](https://github.com/vadimgrn/usbip-win2/releases).
2. Download `k400ptp.exe` from [Releases](https://github.com/magfje/k400-touchpad/releases) (or build it with `cargo build --release`) and drop it in its own folder, e.g. `%LOCALAPPDATA%\Programs\K400 Touchpad\`.
3. Run `k400ptp.exe`. You'll get a tray icon (green = active) with a **Start with Windows** toggle.

Pointer speed, scroll direction, tap-to-click, and pinch settings all live in Windows under **Settings > Bluetooth & devices > Touchpad**.

## Config

On first run it creates a `config.json` next to the exe. Saving the file reloads settings automatically.

| Setting | Default | What it does |
|---|---|---|
| `edge_scroll` | `true` | Slide one finger up/down along the right edge to scroll |
| `edge_scroll_width` | `200` | Width of the edge zone in pad units (pad is 3570 wide, ~19 units/mm) |
| `edge_decide_dist` | `90` | Distance a finger moves in the edge zone before deciding scroll vs. pointer |

## Repo layout

- `src/hidpp.rs` — talks HID++ 2.0 over the Unifying receiver (discovery, raw mode, wake/reconnect)
- `src/usbip.rs` — localhost USB/IP server, Precision Touchpad HID descriptors, and `usbip.exe` attach/detach
- `src/bridge.rs` — translates K400 frames into PTP contacts + right-edge scroll
- `src/tray.rs` — minimal Win32 tray icon and menu
- `src/main.rs` — main loop, config reload, and logging

Run `k400ptp.exe --quit` to stop a running instance cleanly. Logs are written to `k400ptp.log` next to the exe.
