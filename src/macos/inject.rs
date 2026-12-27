//! CoreGraphics `CGEventPost` input injection for macOS (Omarchy -> macOS).
//!
//! Injects mouse motion (with Left/Right/Other drag events while buttons are
//! held), buttons (with 500ms/5px multi-click tracking), Wayland-axis scroll
//! events (sign-flipped to macOS convention with fractional accumulation), and
//! keyboard events with full `CGEventFlags` derived from held keys + XKB
//! `Msg::Modifiers`. Guarantees `end_controlled()` / `Drop` releases every held
//! synthetic key and mouse button.

use std::collections::BTreeSet;
use std::ptr;
use std::time::{Duration, Instant};

use crate::core::Side;
use crate::debug;
use crate::macos::ffi;
use crate::macos::keys::{
    SYNTHETIC_EVENT_TAG, btn, cg_flags, compute_cg_flags, evdev, evdev_button_to_macos, evdev_to_macos, mac_vk, xkb,
};
use crate::macos::topology::{Point, VirtualDesktop, cursor_position};
use crate::macos::xkb::XkbKeymap;
use crate::proto::Msg;

const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(500);
const MULTI_CLICK_MAX_DIST_PX: f64 = 5.0;
const EDGE_INSET_PX: f64 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseKind {
    Moved,
    LeftDown,
    LeftUp,
    LeftDragged,
    RightDown,
    RightUp,
    RightDragged,
    OtherDown,
    OtherUp,
    OtherDragged,
}

/// Pure injection state machine (unit-tested without touching live OS input).
#[derive(Debug, Default)]
pub struct InjectState {
    pub cursor: Option<Point>,
    pub held_keys: BTreeSet<u32>,
    pub held_buttons: BTreeSet<u32>,
    pub xkb_depressed: u32,
    pub xkb_locked: u32,
    pub xkb_group: u32,
    pub last_posted_flags: u64,
    pub xkb_map: Option<XkbKeymap>,
    last_click_btn: Option<u32>,
    last_click_pos: Option<Point>,
    last_click_time: Option<Instant>,
    click_count: i64,
    // Pending Wayland axis frame batch (flushed on Msg::Frame)
    axis_source: Option<u32>,
    axis_v120: [i32; 2],
    axis_val: [f32; 2],
    has_axis: bool,
    scroll_rem: [f64; 2],
    last_scroll_lines: Option<bool>,
}

impl InjectState {
    pub fn new() -> Self {
        Self::default()
    }

    fn motion_kind(&self) -> (MouseKind, i64) {
        if self.held_buttons.contains(&btn::BTN_LEFT) {
            (MouseKind::LeftDragged, 0)
        } else if self.held_buttons.contains(&btn::BTN_RIGHT) {
            (MouseKind::RightDragged, 1)
        } else if let Some(&other) = self.held_buttons.iter().next() {
            (MouseKind::OtherDragged, evdev_button_to_macos(other))
        } else {
            (MouseKind::Moved, 0)
        }
    }

    pub fn apply_motion(
        &mut self,
        vd: &VirtualDesktop,
        fallback: Point,
        dx: f64,
        dy: f64,
        active_edges: &[Side],
    ) -> (Point, Option<(Side, f32)>) {
        let cur = self.cursor.unwrap_or(fallback);
        let candidate = Point::new(cur.x + dx, cur.y + dy);

        for &side in active_edges {
            if let Some(y) = vd.crossed_edge(candidate, side) {
                let clamped = vd.clamp(candidate);
                self.cursor = Some(clamped);
                return (clamped, Some((side, y)));
            }
        }

        let clamped = vd.clamp(candidate);
        self.cursor = Some(clamped);
        (clamped, None)
    }

    fn handle_button(&mut self, button: u32, pressed: bool, pos: Point, now: Instant) -> (MouseKind, i64, i64) {
        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }

        let click_state = if pressed {
            let same = self.last_click_btn == Some(button);
            let recent = self.last_click_time.is_some_and(|t| now.saturating_duration_since(t) <= MULTI_CLICK_WINDOW);
            let close = self.last_click_pos.is_some_and(|p| {
                let dx = pos.x - p.x;
                let dy = pos.y - p.y;
                (dx * dx + dy * dy).sqrt() <= MULTI_CLICK_MAX_DIST_PX
            });
            self.click_count = if same && recent && close { self.click_count.saturating_add(1) } else { 1 };
            self.last_click_btn = Some(button);
            self.last_click_pos = Some(pos);
            self.last_click_time = Some(now);
            self.click_count
        } else if self.last_click_btn == Some(button) {
            self.click_count.max(1)
        } else {
            1
        };

        let kind = match (button, pressed) {
            (btn::BTN_LEFT, true) => MouseKind::LeftDown,
            (btn::BTN_LEFT, false) => MouseKind::LeftUp,
            (btn::BTN_RIGHT, true) => MouseKind::RightDown,
            (btn::BTN_RIGHT, false) => MouseKind::RightUp,
            (_, true) => MouseKind::OtherDown,
            (_, false) => MouseKind::OtherUp,
        };
        (kind, evdev_button_to_macos(button), click_state)
    }

    /// Flush buffered Wayland axis messages on `Msg::Frame`, returning
    /// `Some((is_lines, wheel1_vertical, wheel2_horizontal))` in macOS sign convention.
    pub fn flush_axis_frame(&mut self) -> Option<(bool, i32, i32)> {
        if !self.has_axis {
            self.axis_source = None;
            return None;
        }
        let is_lines = self.axis_v120 != [0, 0] || self.axis_source == Some(0);
        if self.last_scroll_lines != Some(is_lines) {
            self.scroll_rem = [0.0, 0.0];
            self.last_scroll_lines = Some(is_lines);
        }

        // Wayland -> macOS sign flip:
        // Wayland vertical > 0 = DOWN -> macOS wheel1 = -vertical
        // Wayland horizontal > 0 = RIGHT -> macOS wheel2 = -horizontal
        let (raw_w1, raw_w2) = if is_lines {
            let w1 = if self.axis_v120[0] != 0 {
                -(self.axis_v120[0] as f64) / 120.0 * 3.0
            } else {
                -(self.axis_val[0] as f64) / 15.0 * 3.0
            };
            let w2 = if self.axis_v120[1] != 0 {
                -(self.axis_v120[1] as f64) / 120.0 * 3.0
            } else {
                -(self.axis_val[1] as f64) / 15.0 * 3.0
            };
            (w1, w2)
        } else {
            (-(self.axis_val[0] as f64), -(self.axis_val[1] as f64))
        };

        self.axis_source = None;
        self.axis_v120 = [0, 0];
        self.axis_val = [0.0, 0.0];
        self.has_axis = false;

        let t1 = raw_w1 + self.scroll_rem[0];
        let t2 = raw_w2 + self.scroll_rem[1];
        let w1 = t1.trunc();
        let w2 = t2.trunc();
        self.scroll_rem[0] = t1 - w1;
        self.scroll_rem[1] = t2 - w2;

        let i1 = w1.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
        let i2 = w2.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
        if i1 == 0 && i2 == 0 { None } else { Some((is_lines, i1, i2)) }
    }

    pub fn current_flags(&self, current_evdev: Option<u32>) -> u64 {
        compute_cg_flags(&self.held_keys, self.xkb_depressed, self.xkb_locked, current_evdev)
    }

    /// Update held keys and immediately clear corresponding `xkb_depressed` bits
    /// when a modifier key is released (so a `Key { pressed: false }` arriving
    /// before `Msg::Modifiers` never leaves a modifier flag stuck active).
    pub fn on_key(&mut self, key: u32, pressed: bool) -> (u64, Option<char>) {
        if pressed {
            self.held_keys.insert(key);
        } else {
            self.held_keys.remove(&key);
            match key {
                evdev::KEY_LEFTSHIFT | evdev::KEY_RIGHTSHIFT
                    if !self.held_keys.contains(&evdev::KEY_LEFTSHIFT)
                        && !self.held_keys.contains(&evdev::KEY_RIGHTSHIFT) =>
                {
                    self.xkb_depressed &= !xkb::SHIFT;
                }
                evdev::KEY_LEFTCTRL | evdev::KEY_RIGHTCTRL
                    if !self.held_keys.contains(&evdev::KEY_LEFTCTRL)
                        && !self.held_keys.contains(&evdev::KEY_RIGHTCTRL) =>
                {
                    self.xkb_depressed &= !xkb::CTRL;
                }
                evdev::KEY_LEFTALT | evdev::KEY_RIGHTALT
                    if !self.held_keys.contains(&evdev::KEY_LEFTALT)
                        && !self.held_keys.contains(&evdev::KEY_RIGHTALT) =>
                {
                    self.xkb_depressed &= !(xkb::MOD1 | xkb::MOD5);
                }
                evdev::KEY_LEFTMETA | evdev::KEY_RIGHTMETA
                    if !self.held_keys.contains(&evdev::KEY_LEFTMETA)
                        && !self.held_keys.contains(&evdev::KEY_RIGHTMETA) =>
                {
                    self.xkb_depressed &= !xkb::MOD4;
                }
                _ => {}
            }
        }

        let mut flags = self.current_flags(Some(key));
        self.last_posted_flags = self.current_flags(None);

        // Apply remote XKB layout Unicode override for printable non-shortcut keys.
        let unicode = if pressed {
            let shortcut = (flags & (cg_flags::CONTROL | cg_flags::COMMAND)) != 0;
            if !shortcut {
                let shift = (flags & cg_flags::SHIFT) != 0;
                let caps = (flags & cg_flags::ALPHA_SHIFT) != 0;
                let altgr = (self.xkb_depressed & xkb::MOD5) != 0 || self.held_keys.contains(&evdev::KEY_RIGHTALT);
                let ch = self
                    .xkb_map
                    .as_ref()
                    .and_then(|km| km.lookup(key, self.xkb_group, shift, caps, altgr));
                if ch.is_some() && altgr {
                    // Strip Option/Alternate so macOS inserts the exact XKB AltGr glyph
                    // rather than interpreting Option+key locally.
                    flags &= !(cg_flags::ALTERNATE | cg_flags::DEV_LALT | cg_flags::DEV_RALT);
                }
                ch
            } else {
                None
            }
        } else {
            None
        };

        (flags, unicode)
    }

    /// Update XKB modifier and active layout group state from `Msg::Modifiers`.
    /// Returns `Some((vk, new_flags))` when effective `CGEventFlags` changed so
    /// `MacInject` emits a `kCGEventFlagsChanged` event immediately to macOS apps.
    pub fn on_modifiers(&mut self, depressed: u32, locked: u32, group: u32) -> Option<(u16, u64)> {
        self.xkb_depressed = depressed;
        self.xkb_locked = locked;
        self.xkb_group = group;
        let new_flags = self.current_flags(None);
        let diff = new_flags ^ self.last_posted_flags;
        if diff == 0 {
            return None;
        }
        self.last_posted_flags = new_flags;
        let vk = if (diff & cg_flags::SHIFT) != 0 {
            mac_vk::KVK_SHIFT
        } else if (diff & cg_flags::CONTROL) != 0 {
            mac_vk::KVK_CONTROL
        } else if (diff & cg_flags::ALTERNATE) != 0 {
            mac_vk::KVK_OPTION
        } else if (diff & cg_flags::COMMAND) != 0 {
            mac_vk::KVK_COMMAND
        } else if (diff & cg_flags::ALPHA_SHIFT) != 0 {
            mac_vk::KVK_CAPS_LOCK
        } else {
            mac_vk::KVK_SHIFT
        };
        Some((vk, new_flags))
    }

    pub fn set_keymap(&mut self, raw: &[u8]) {
        if raw.is_empty() {
            self.xkb_map = None;
            self.xkb_group = 0;
        } else {
            // Preserve active `self.xkb_group` across mid-session `Msg::Keymap` updates.
            self.xkb_map = XkbKeymap::parse(raw);
        }
    }

    pub fn drain_release(&mut self) -> (Vec<u32>, Vec<u32>) {
        let buttons: Vec<u32> = std::mem::take(&mut self.held_buttons).into_iter().collect();
        let keys: Vec<u32> = std::mem::take(&mut self.held_keys).into_iter().collect();
        self.xkb_depressed = 0;
        self.xkb_locked = 0;
        self.xkb_group = 0;
        self.xkb_map = None;
        self.last_posted_flags = 0;
        self.cursor = None;
        self.axis_source = None;
        self.axis_v120 = [0, 0];
        self.axis_val = [0.0, 0.0];
        self.has_axis = false;
        self.scroll_rem = [0.0, 0.0];
        self.last_click_btn = None;
        self.last_click_pos = None;
        self.last_click_time = None;
        self.click_count = 1;
        (buttons, keys)
    }
}

struct SendEventSource {
    raw: ffi::CGEventSourceRef,
}

unsafe impl Send for SendEventSource {}

impl SendEventSource {
    fn new() -> Option<Self> {
        let raw = unsafe { ffi::CGEventSourceCreate(ffi::kCGEventSourceStatePrivate) };
        if raw.is_null() { None } else { Some(Self { raw }) }
    }
}

impl Drop for SendEventSource {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::CFRelease(self.raw as ffi::CFTypeRef) };
        }
    }
}

pub struct MacInject {
    source: Option<SendEventSource>,
    desktop: VirtualDesktop,
    state: InjectState,
}

impl MacInject {
    pub fn new() -> Self {
        let desktop = VirtualDesktop::query().unwrap_or_else(|_| VirtualDesktop::from_displays(Vec::new()));
        Self { source: SendEventSource::new(), desktop, state: InjectState::new() }
    }

    fn source_ptr(&self) -> ffi::CGEventSourceRef {
        self.source.as_ref().map(|s| s.raw).unwrap_or(ptr::null_mut())
    }

    fn current_cursor(&mut self) -> Point {
        if let Some(p) = self.state.cursor {
            return p;
        }
        let p = cursor_position().unwrap_or_else(|_| self.desktop.safe_anchor());
        self.state.cursor = Some(p);
        p
    }

    pub fn begin_controlled(&mut self, keymap: &[u8]) {
        if let Ok(vd) = VirtualDesktop::query() {
            self.desktop = vd;
        }
        self.end_controlled();
        self.state.set_keymap(keymap);
    }

    pub fn warp(&mut self, side: Side, y: f32) {
        if let Ok(vd) = VirtualDesktop::query() {
            self.desktop = vd;
        }
        let target = self.desktop.warp_point(side, y, EDGE_INSET_PX);
        self.state.cursor = Some(target);
        unsafe {
            let _ = ffi::CGWarpMouseCursorPosition(ffi::CGPoint { x: target.x, y: target.y });
            // Clear macOS's 250ms post-warp local-event suppression timer.
            let _ = ffi::CGAssociateMouseAndMouseCursorPosition(true);
        }
        self.post_motion(target, 0.0, 0.0);
    }

    /// Inject one forwarded Reach message. Returns `Some((side, y))` if pointer
    /// motion pushed past one of `active_edges` so `Core::edge` can emit `Cross`.
    pub fn inject(&mut self, msg: Msg, active_edges: &[Side]) -> Option<(Side, f32)> {
        match msg {
            Msg::Motion { dx, dy } => {
                let fallback = self.current_cursor();
                let (dest, crossed) =
                    self.state.apply_motion(&self.desktop, fallback, dx as f64, dy as f64, active_edges);
                self.post_motion(dest, dx as f64, dy as f64);
                crossed
            }
            Msg::Button { button, pressed } => {
                self.post_button(button, pressed);
                None
            }
            Msg::AxisSource { source } => {
                self.state.axis_source = Some(source);
                None
            }
            Msg::AxisValue120 { axis, value120 } => {
                if (axis as usize) < 2 {
                    self.state.axis_v120[axis as usize] += value120;
                    self.state.has_axis = true;
                }
                None
            }
            Msg::Axis { axis, value } => {
                if (axis as usize) < 2 {
                    self.state.axis_val[axis as usize] += value;
                    self.state.has_axis = true;
                }
                None
            }
            Msg::AxisStop { .. } => None,
            Msg::Frame => {
                if let Some((is_lines, w1, w2)) = self.state.flush_axis_frame() {
                    self.post_scroll(is_lines, w1, w2);
                }
                None
            }
            Msg::Keymap { keymap } => {
                self.state.set_keymap(&keymap);
                None
            }
            Msg::Key { key, pressed } => {
                self.post_key(key, pressed);
                None
            }
            Msg::Modifiers { depressed, locked, group, .. } => {
                if let Some((vk, new_flags)) = self.state.on_modifiers(depressed, locked, group) {
                    self.post_flags_changed(vk, new_flags);
                }
                None
            }
            _ => None,
        }
    }

    /// Safety invariant: release every currently held synthetic key and button.
    pub fn end_controlled(&mut self) {
        let (buttons, keys) = self.state.drain_release();
        for b in buttons {
            self.post_button(b, false);
        }
        for k in keys {
            self.post_key(k, false);
        }
        self.state.cursor = None;
    }

    fn cg_event_type(kind: MouseKind) -> ffi::CGEventType {
        match kind {
            MouseKind::Moved => ffi::kCGEventMouseMoved,
            MouseKind::LeftDown => ffi::kCGEventLeftMouseDown,
            MouseKind::LeftUp => ffi::kCGEventLeftMouseUp,
            MouseKind::LeftDragged => ffi::kCGEventLeftMouseDragged,
            MouseKind::RightDown => ffi::kCGEventRightMouseDown,
            MouseKind::RightUp => ffi::kCGEventRightMouseUp,
            MouseKind::RightDragged => ffi::kCGEventRightMouseDragged,
            MouseKind::OtherDown => ffi::kCGEventOtherMouseDown,
            MouseKind::OtherUp => ffi::kCGEventOtherMouseUp,
            MouseKind::OtherDragged => ffi::kCGEventOtherMouseDragged,
        }
    }

    fn cg_mouse_button(num: i64) -> ffi::CGMouseButton {
        match num {
            0 => ffi::kCGMouseButtonLeft,
            1 => ffi::kCGMouseButtonRight,
            2 => ffi::kCGMouseButtonCenter,
            n if n > 2 && n <= u32::MAX as i64 => n as ffi::CGMouseButton,
            _ => ffi::kCGMouseButtonCenter,
        }
    }

    fn post_motion(&self, pos: Point, dx: f64, dy: f64) {
        let (kind, btn_num) = self.state.motion_kind();
        let flags = self.state.current_flags(None);
        unsafe {
            let Some(ev) = ffi::CfOwned::from_raw(ffi::CGEventCreateMouseEvent(
                self.source_ptr(),
                Self::cg_event_type(kind),
                ffi::CGPoint { x: pos.x, y: pos.y },
                Self::cg_mouse_button(btn_num),
            )) else {
                return;
            };
            if matches!(kind, MouseKind::LeftDragged | MouseKind::RightDragged | MouseKind::OtherDragged) {
                ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventClickState, self.state.click_count.max(1));
            }
            if matches!(kind, MouseKind::OtherDragged) {
                ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventButtonNumber, btn_num);
            }
            if dx != 0.0 || dy != 0.0 {
                ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventDeltaX, dx.round() as i64);
                ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventDeltaY, dy.round() as i64);
            }
            ffi::CGEventSetFlags(ev.as_ptr(), flags);
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGEventSourceUserData, SYNTHETIC_EVENT_TAG);
            ffi::CGEventPost(ffi::kCGHIDEventTap, ev.as_ptr());
        }
    }

    fn post_button(&mut self, button: u32, pressed: bool) {
        let pos = self.current_cursor();
        let (kind, btn_num, click_state) = self.state.handle_button(button, pressed, pos, Instant::now());
        let flags = self.state.current_flags(None);
        unsafe {
            let Some(ev) = ffi::CfOwned::from_raw(ffi::CGEventCreateMouseEvent(
                self.source_ptr(),
                Self::cg_event_type(kind),
                ffi::CGPoint { x: pos.x, y: pos.y },
                Self::cg_mouse_button(btn_num),
            )) else {
                return;
            };
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventClickState, click_state);
            if matches!(kind, MouseKind::OtherDown | MouseKind::OtherUp) {
                ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGMouseEventButtonNumber, btn_num);
            }
            ffi::CGEventSetFlags(ev.as_ptr(), flags);
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGEventSourceUserData, SYNTHETIC_EVENT_TAG);
            ffi::CGEventPost(ffi::kCGHIDEventTap, ev.as_ptr());
        }
    }

    fn post_scroll(&self, is_lines: bool, wheel1: i32, wheel2: i32) {
        let unit = if is_lines { ffi::kCGScrollEventUnitLine } else { ffi::kCGScrollEventUnitPixel };
        let flags = self.state.current_flags(None);
        unsafe {
            let Some(ev) =
                ffi::CfOwned::from_raw(ffi::CGEventCreateScrollWheelEvent2(self.source_ptr(), unit, 2, wheel1, wheel2, 0))
            else {
                return;
            };
            ffi::CGEventSetFlags(ev.as_ptr(), flags);
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGEventSourceUserData, SYNTHETIC_EVENT_TAG);
            ffi::CGEventPost(ffi::kCGHIDEventTap, ev.as_ptr());
        }
    }

    fn post_flags_changed(&self, vk: u16, flags: u64) {
        unsafe {
            let Some(ev) = ffi::CfOwned::from_raw(ffi::CGEventCreateKeyboardEvent(self.source_ptr(), vk, false)) else {
                return;
            };
            ffi::CGEventSetType(ev.as_ptr(), ffi::kCGEventFlagsChanged);
            ffi::CGEventSetFlags(ev.as_ptr(), flags);
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGEventSourceUserData, SYNTHETIC_EVENT_TAG);
            ffi::CGEventPost(ffi::kCGHIDEventTap, ev.as_ptr());
        }
    }

    fn post_key(&mut self, key: u32, pressed: bool) {
        let (flags, unicode) = self.state.on_key(key, pressed);
        let Some(vk) = evdev_to_macos(key) else {
            debug!("ignoring unmapped evdev key {key}");
            return;
        };
        unsafe {
            let Some(ev) = ffi::CfOwned::from_raw(ffi::CGEventCreateKeyboardEvent(self.source_ptr(), vk, pressed)) else {
                return;
            };
            ffi::CGEventSetFlags(ev.as_ptr(), flags);
            if let Some(ch) = unicode {
                let mut utf16 = [0u16; 2];
                let slice = ch.encode_utf16(&mut utf16);
                ffi::CGEventKeyboardSetUnicodeString(ev.as_ptr(), slice.len(), slice.as_ptr());
            }
            ffi::CGEventSetIntegerValueField(ev.as_ptr(), ffi::kCGEventSourceUserData, SYNTHETIC_EVENT_TAG);
            ffi::CGEventPost(ffi::kCGHIDEventTap, ev.as_ptr());
        }
    }
}

impl Drop for MacInject {
    fn drop(&mut self) {
        if !self.state.held_keys.is_empty() || !self.state.held_buttons.is_empty() {
            self.end_controlled();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::keys::{evdev, xkb};
    use crate::macos::topology::{Display, Rect};

    fn test_vd() -> VirtualDesktop {
        VirtualDesktop::from_displays(vec![Display {
            id: 1,
            bounds: Rect::new(0.0, 0.0, 1728.0, 1117.0),
            scale: 2.0,
            is_primary: true,
        }])
    }

    #[test]
    fn drag_multiclick_and_edge_exit_work_cleanly() {
        let vd = test_vd();
        let mut st = InjectState::new();
        let t0 = Instant::now();
        let p = Point::new(1716.0, 558.0);
        st.cursor = Some(p);

        assert_eq!(st.motion_kind(), (MouseKind::Moved, 0));
        let (k, _, clicks) = st.handle_button(btn::BTN_LEFT, true, p, t0);
        assert_eq!((k, clicks), (MouseKind::LeftDown, 1));
        assert_eq!(st.motion_kind(), (MouseKind::LeftDragged, 0));

        st.handle_button(btn::BTN_LEFT, false, p, t0 + Duration::from_millis(40));
        let (_, _, clicks2) = st.handle_button(btn::BTN_LEFT, true, Point::new(1717.0, 558.0), t0 + Duration::from_millis(180));
        assert_eq!(clicks2, 2);

        // Push right past edge -> reports Side::Right exit
        let (clamped, crossed) = st.apply_motion(&vd, p, 30.0, 0.0, &[Side::Right]);
        assert_eq!(crossed.expect("right exit").0, Side::Right);
        assert!((clamped.x - 1727.0).abs() < 1e-6);

        // drain_release clears all held inputs & resets cursor
        st.held_keys.insert(evdev::KEY_LEFTMETA);
        st.xkb_depressed = xkb::MOD4;
        let (btns, keys) = st.drain_release();
        assert_eq!(btns, vec![btn::BTN_LEFT]);
        assert_eq!(keys, vec![evdev::KEY_LEFTMETA]);
        assert!(st.held_buttons.is_empty());
        assert!(st.held_keys.is_empty());
        assert!(st.cursor.is_none());
    }

    #[test]
    fn axis_frame_flips_wayland_signs_to_macos() {
        let mut st = InjectState::new();
        // Wayland smooth scroll down (+10) and right (+4) -> macOS wheel1 = -10, wheel2 = -4
        st.axis_source = Some(1);
        st.axis_val[0] = 10.0;
        st.axis_val[1] = 4.0;
        st.has_axis = true;
        assert_eq!(st.flush_axis_frame(), Some((false, -10, -4)));

        // Wayland discrete wheel up (-120) -> macOS wheel1 = +3 lines
        st.axis_source = Some(0);
        st.axis_v120[0] = -120;
        st.has_axis = true;
        assert_eq!(st.flush_axis_frame(), Some((true, 3, 0)));
    }

    #[test]
    fn releasing_modifier_key_clears_xkb_flag_and_modifiers_emits_flags_changed() {
        let mut st = InjectState::new();
        // Linux sends Key(LEFTSHIFT, true) then Modifiers(SHIFT)
        let (f1, _) = st.on_key(evdev::KEY_LEFTSHIFT, true);
        assert_ne!(f1 & cg_flags::SHIFT, 0);
        assert!(st.on_modifiers(xkb::SHIFT, 0, 0).is_none()); // already matches last_posted_flags

        // Linux sends Key(LEFTSHIFT, false) BEFORE Modifiers(0) -> flag must clear immediately!
        let (f2, _) = st.on_key(evdev::KEY_LEFTSHIFT, false);
        assert_eq!(f2 & cg_flags::SHIFT, 0);
        assert_eq!(st.xkb_depressed & xkb::SHIFT, 0);

        // Standalone Modifiers(MOD4) change (without Key event) emits flagsChanged!
        let (vk, f3) = st.on_modifiers(xkb::MOD4, 0, 0).expect("should emit flagsChanged");
        assert_eq!(vk, mac_vk::KVK_COMMAND);
        assert_ne!(f3 & cg_flags::COMMAND, 0);

        // Releasing via Modifiers(0) also emits flagsChanged!
        let (vk2, f4) = st.on_modifiers(0, 0, 0).expect("should emit flagsChanged on release");
        assert_eq!(vk2, mac_vk::KVK_COMMAND);
        assert_eq!(f4 & cg_flags::COMMAND, 0);
    }

    #[test]
    fn xkb_keymap_handles_group_switch_shortcuts_and_clears_on_leave_or_empty() {
        let dual = b"xkb_keymap { xkb_keycodes \"evdev\" { <AD01> = 24; <AC01> = 38; }; xkb_symbols \"us+fr\" { key <AD01> { type[1]= \"ALPHABETIC\", symbols[1]= [ q, Q ], symbols[2]= [ a, A ] }; key <AC01> { symbols[1]= [ a, A ], symbols[2]= [ q, Q ] }; }; };";
        let mut st = InjectState::new();
        st.set_keymap(dual);

        // Group 0 (US): KEY_Q -> 'q', KEY_A -> 'a'
        assert_eq!(st.on_key(evdev::KEY_Q, true).1, Some('q'));
        st.on_key(evdev::KEY_Q, false);

        // Switch to Group 1 (French AZERTY) via Modifiers -> KEY_Q -> 'a', KEY_A -> 'q'
        st.on_modifiers(0, 0, 1);
        assert_eq!(st.on_key(evdev::KEY_Q, true).1, Some('a'));
        st.on_key(evdev::KEY_Q, false);
        assert_eq!(st.on_key(evdev::KEY_A, true).1, Some('q'));
        st.on_key(evdev::KEY_A, false);

        // Mid-session Msg::Keymap update MUST preserve active group 1!
        st.set_keymap(dual);
        assert_eq!(st.xkb_group, 1);
        assert_eq!(st.on_key(evdev::KEY_Q, true).1, Some('a'));
        st.on_key(evdev::KEY_Q, false);

        // Cmd+Q shortcut -> NO unicode override so Cmd+Q works natively
        st.on_key(evdev::KEY_LEFTMETA, true);
        assert_eq!(st.on_key(evdev::KEY_Q, true).1, None);

        // drain_release (end_controlled) MUST clear stale keymap & group!
        st.drain_release();
        assert!(st.xkb_map.is_none());
        assert_eq!(st.xkb_group, 0);

        // set_keymap(b"") from a subsequent empty-keymap peer MUST also clear!
        st.set_keymap(dual);
        assert!(st.xkb_map.is_some());
        st.set_keymap(b"");
        assert!(st.xkb_map.is_none());
        assert_eq!(st.xkb_group, 0);
    }
}
