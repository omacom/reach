//! CoreGraphics `CGEventTap` input capture for macOS.
//!
//! Runs on a dedicated `CFRunLoopRunInMode` thread with a 250ms
//! `CGEventTapIsEnabled` watchdog, `SetsCursorInBackground=true` background
//! cursor hiding, 1:1 `CGDisplayHideCursor`/`CGDisplayShowCursor` pairing, and
//! in-tap emergency release hotkey (`Left Ctrl+Shift+Alt+Cmd`).

use std::collections::BTreeSet;
use std::ffi::c_void;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core::Side;
use crate::macos::ffi;
use crate::macos::keys::{
    ModifierCaptureState, SYNTHETIC_EVENT_TAG, ScrollGestureTracker, macos_button_to_evdev, macos_to_evdev,
};
use crate::macos::topology::{Point, VirtualDesktop};
use crate::proto::Msg;
use crate::{debug, info};

const BOUNDS_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const EDGE_HIT_MIN_INTERVAL: Duration = Duration::from_millis(50);
const EDGE_TOLERANCE_PX: f64 = 2.0;
const EDGE_INSET_PX: f64 = 12.0;

pub enum LocalEvent {
    EdgeHit { side: Side, y: f32 },
    Input(Vec<Msg>),
    ReleaseHotkey,
}

#[derive(Clone)]
struct LocalTx {
    tx: Sender<LocalEvent>,
    wake: Arc<UnixStream>,
}

impl LocalTx {
    fn send(&self, ev: LocalEvent) {
        if self.tx.send(ev).is_ok() {
            let _ = (&*self.wake).write(&[1]);
        }
    }
}

/// Tracks local vs captured mouse buttons so:
/// 1. Local drags hitting a screen edge never trigger a crossing mid-drag.
/// 2. Orphan `MouseUp` events for buttons pressed locally before capture pass
///    straight through to macOS instead of being swallowed.
#[derive(Debug, Default)]
pub struct ButtonCaptureGate {
    local_held: BTreeSet<u32>,
    captured_held: BTreeSet<u32>,
}

impl ButtonCaptureGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset_captured(&mut self) {
        self.captured_held.clear();
    }

    pub fn has_local_drag(&self) -> bool {
        !self.local_held.is_empty()
    }

    /// Record a button event when NOT capturing; always passes through locally.
    pub fn on_local_button(&mut self, button: u32, pressed: bool) {
        if pressed {
            self.local_held.insert(button);
        } else {
            self.local_held.remove(&button);
        }
    }

    /// Handle a button event while capturing. Returns `true` if the event should
    /// be forwarded to the remote peer and swallowed locally, or `false` if it
    /// is an orphan `MouseUp` for a pre-capture local press that must pass
    /// through to macOS.
    pub fn on_captured_button(&mut self, button: u32, pressed: bool) -> bool {
        if pressed {
            self.captured_held.insert(button);
            true
        } else if self.captured_held.remove(&button) {
            true
        } else {
            self.local_held.remove(&button);
            false
        }
    }
}

/// Tracks non-modifier keys pressed while capturing so an orphan `KeyUp` for a
/// key pressed locally *before* crossing onto Linux passes through to macOS
/// instead of being swallowed (leaving the Mac app stuck repeating the key).
#[derive(Debug, Default)]
pub struct KeyCaptureGate {
    captured_held: BTreeSet<u32>,
}

impl KeyCaptureGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.captured_held.clear();
    }

    /// Returns `true` if the key event should be forwarded to the remote peer
    /// and swallowed locally, or `false` if it is an orphan `KeyUp` that must
    /// pass through to macOS.
    pub fn on_captured_key(&mut self, key: u32, pressed: bool) -> bool {
        if pressed {
            self.captured_held.insert(key);
            true
        } else {
            self.captured_held.remove(&key)
        }
    }
}

struct TapInner {
    active_edges: Vec<Side>,
    modifiers: ModifierCaptureState,
    scroll_gesture: ScrollGestureTracker,
    buttons: ButtonCaptureGate,
    keys: KeyCaptureGate,
    last_edge_hit: Option<Instant>,
    desktop: VirtualDesktop,
    desktop_refreshed: Instant,
}

struct SharedTap {
    tx: LocalTx,
    capturing: AtomicBool,
    controlled: AtomicBool,
    cursor_hidden: AtomicBool,
    mouse_disassociated: AtomicBool,
    stop_requested: AtomicBool,
    tap_port_ptr: AtomicUsize,
    inner: Mutex<TapInner>,
}

impl SharedTap {
    fn refresh_desktop_locked(inner: &mut TapInner, force: bool) {
        if (force || inner.desktop_refreshed.elapsed() >= BOUNDS_REFRESH_INTERVAL)
            && let Ok(vd) = VirtualDesktop::query()
        {
            inner.desktop = vd;
            inner.desktop_refreshed = Instant::now();
        }
    }

    fn start_capture(&self) -> bool {
        let live_flags = unsafe { ffi::CGEventSourceFlagsState(ffi::kCGEventSourceStateCombinedSessionState) };
        let anchor = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            Self::refresh_desktop_locked(&mut inner, true);
            inner.modifiers.seed_from_flags(live_flags);
            inner.scroll_gesture.reset();
            inner.buttons.reset_captured();
            inner.keys.reset();
            inner.desktop.safe_anchor()
        };

        self.capturing.store(true, Ordering::SeqCst);

        unsafe {
            if !self.mouse_disassociated.swap(true, Ordering::SeqCst) {
                let err = ffi::CGAssociateMouseAndMouseCursorPosition(false);
                if err != ffi::kCGErrorSuccess {
                    self.mouse_disassociated.store(false, Ordering::SeqCst);
                    self.capturing.store(false, Ordering::SeqCst);
                    info!("CGAssociateMouseAndMouseCursorPosition(false) failed: {err}");
                    return false;
                }
            }

            let warp_err = ffi::CGWarpMouseCursorPosition(ffi::CGPoint { x: anchor.x, y: anchor.y });
            if warp_err != ffi::kCGErrorSuccess {
                debug!("CGWarpMouseCursorPosition(anchor) returned {warp_err}");
            }

            if !self.cursor_hidden.swap(true, Ordering::SeqCst) {
                let prop_err = ffi::enable_background_cursor_control();
                if prop_err != ffi::kCGErrorSuccess {
                    debug!("SetsCursorInBackground returned {prop_err}");
                }
                let err = ffi::CGDisplayHideCursor(ffi::CGMainDisplayID());
                if err != ffi::kCGErrorSuccess {
                    debug!("CGDisplayHideCursor returned {err}");
                    self.cursor_hidden.store(false, Ordering::SeqCst);
                }
            }
        }
        true
    }

    /// Idempotently restores local mouse association, optional warp to `(side, y)`,
    /// and cursor visibility.
    fn restore_local(&self, warp: Option<(Side, f32)>) {
        self.capturing.store(false, Ordering::SeqCst);

        let warp_point = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.modifiers.reset();
            inner.scroll_gesture.reset();
            inner.buttons.reset_captured();
            inner.keys.reset();
            inner.last_edge_hit = Some(Instant::now());
            warp.map(|(side, y)| {
                Self::refresh_desktop_locked(&mut inner, true);
                inner.desktop.warp_point(side, y, EDGE_INSET_PX)
            })
        };

        unsafe {
            // Warp BEFORE re-associating to clear macOS's 250ms post-warp suppression interval.
            if let Some(p) = warp_point {
                let err = ffi::CGWarpMouseCursorPosition(ffi::CGPoint { x: p.x, y: p.y });
                if err != ffi::kCGErrorSuccess {
                    debug!("CGWarpMouseCursorPosition(return) returned {err}");
                }
            }

            if self.mouse_disassociated.swap(false, Ordering::SeqCst) || warp_point.is_some() {
                let err = ffi::CGAssociateMouseAndMouseCursorPosition(true);
                if err != ffi::kCGErrorSuccess {
                    info!("CGAssociateMouseAndMouseCursorPosition(true) failed: {err}");
                }
            }

            if self.cursor_hidden.swap(false, Ordering::SeqCst) {
                let err = ffi::CGDisplayShowCursor(ffi::CGMainDisplayID());
                if err != ffi::kCGErrorSuccess {
                    info!("CGDisplayShowCursor failed: {err}");
                }
            }
        }
    }

    fn handle_event(&self, event_type: ffi::CGEventType, event: ffi::CGEventRef) -> ffi::CGEventRef {
        if event_type == ffi::kCGEventTapDisabledByTimeout || event_type == ffi::kCGEventTapDisabledByUserInput {
            let tap_ptr = self.tap_port_ptr.load(Ordering::Acquire) as ffi::CFMachPortRef;
            if !tap_ptr.is_null() {
                debug!("macOS disabled CGEventTap ({event_type:#x}); re-enabling");
                unsafe { ffi::CGEventTapEnable(tap_ptr, true) };
            }
            return event;
        }
        if event.is_null() {
            return event;
        }

        // Never intercept synthetic events injected by MacInject.
        let user_data = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGEventSourceUserData) };
        if user_data == SYNTHETIC_EVENT_TAG {
            return event;
        }

        let capturing = self.capturing.load(Ordering::Acquire);

        match event_type {
            ffi::kCGEventMouseMoved
            | ffi::kCGEventLeftMouseDragged
            | ffi::kCGEventRightMouseDragged
            | ffi::kCGEventOtherMouseDragged => {
                let (dx, dy) = read_mouse_deltas(event);
                if capturing {
                    if dx.abs() > f64::EPSILON || dy.abs() > f64::EPSILON {
                        self.tx.send(LocalEvent::Input(vec![Msg::Motion { dx: dx as f32, dy: dy as f32 }]));
                    }
                    return ptr::null_mut();
                }

                // While remote peer controls macOS, MacInject detects return-edge crossing.
                if self.controlled.load(Ordering::Acquire) {
                    return event;
                }

                // Never cross to a remote peer while dragging locally on macOS.
                if any_local_mouse_button_down() {
                    return event;
                }

                let loc = unsafe { ffi::CGEventGetLocation(event) };
                let point = Point::new(loc.x, loc.y);
                let hit = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    if inner.buttons.has_local_drag() {
                        None
                    } else {
                        Self::refresh_desktop_locked(&mut inner, false);
                        let rate_ok = inner.last_edge_hit.is_none_or(|t| t.elapsed() >= EDGE_HIT_MIN_INTERVAL);
                        if !rate_ok || inner.active_edges.is_empty() {
                            None
                        } else {
                            let found = inner
                                .active_edges
                                .iter()
                                .copied()
                                .find_map(|side| inner.desktop.hit_edge(point, dx, side, EDGE_TOLERANCE_PX).map(|y| (side, y)));
                            if found.is_some() {
                                inner.last_edge_hit = Some(Instant::now());
                            }
                            found
                        }
                    }
                };
                if let Some((side, y)) = hit {
                    self.tx.send(LocalEvent::EdgeHit { side, y });
                }
                event
            }

            ffi::kCGEventLeftMouseDown
            | ffi::kCGEventLeftMouseUp
            | ffi::kCGEventRightMouseDown
            | ffi::kCGEventRightMouseUp
            | ffi::kCGEventOtherMouseDown
            | ffi::kCGEventOtherMouseUp => {
                let (button, pressed) = match event_type {
                    ffi::kCGEventLeftMouseDown => (macos_button_to_evdev(0), true),
                    ffi::kCGEventLeftMouseUp => (macos_button_to_evdev(0), false),
                    ffi::kCGEventRightMouseDown => (macos_button_to_evdev(1), true),
                    ffi::kCGEventRightMouseUp => (macos_button_to_evdev(1), false),
                    ffi::kCGEventOtherMouseDown => {
                        let num = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGMouseEventButtonNumber) };
                        (macos_button_to_evdev(num), true)
                    }
                    ffi::kCGEventOtherMouseUp => {
                        let num = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGMouseEventButtonNumber) };
                        (macos_button_to_evdev(num), false)
                    }
                    _ => unreachable!(),
                };
                if !capturing {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    inner.buttons.on_local_button(button, pressed);
                    return event;
                }
                let forward = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    inner.buttons.on_captured_button(button, pressed)
                };
                if !forward {
                    // Orphan MouseUp for a button pressed locally before capture:
                    // let macOS receive it so the local drag does not stick.
                    return event;
                }
                // Per Reach wire spec: every Button MUST be followed by Msg::Frame.
                self.tx.send(LocalEvent::Input(vec![Msg::Button { button, pressed }, Msg::Frame]));
                ptr::null_mut()
            }

            ffi::kCGEventScrollWheel => {
                if !capturing {
                    return event;
                }
                let is_cont = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventIsContinuous) != 0 };
                let pt1 = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventPointDeltaAxis1) };
                let pt2 = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventPointDeltaAxis2) };
                let fp1 = unsafe { ffi::CGEventGetDoubleValueField(event, ffi::kCGScrollWheelEventFixedPtDeltaAxis1) };
                let fp2 = unsafe { ffi::CGEventGetDoubleValueField(event, ffi::kCGScrollWheelEventFixedPtDeltaAxis2) };
                let l1 = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventDeltaAxis1) };
                let l2 = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventDeltaAxis2) };
                let scroll_phase = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventScrollPhase) };
                let momentum_phase = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGScrollWheelEventMomentumPhase) };

                let (msgs, wake_for_stop) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let msgs = inner.scroll_gesture.encode(
                        is_cont,
                        pt1,
                        pt2,
                        fp1,
                        fp2,
                        l1,
                        l2,
                        scroll_phase,
                        momentum_phase,
                        Instant::now(),
                    );
                    let wake = msgs.is_empty() && inner.scroll_gesture.next_stop_deadline().is_some();
                    (msgs, wake)
                };
                if !msgs.is_empty() {
                    self.tx.send(LocalEvent::Input(msgs));
                } else if wake_for_stop {
                    // Wake the main poll loop so it adjusts its timeout to the 25ms AxisStop deadline.
                    self.tx.send(LocalEvent::Input(Vec::new()));
                }
                ptr::null_mut()
            }

            ffi::kCGEventKeyDown | ffi::kCGEventKeyUp => {
                if !capturing {
                    return event;
                }
                let is_repeat = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGKeyboardEventAutorepeat) != 0 };
                // Per Reach wire spec: do NOT forward key repeats (receiving OS handles repeat).
                if event_type == ffi::kCGEventKeyDown && is_repeat {
                    return ptr::null_mut();
                }
                let cg_keycode = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGKeyboardEventKeycode) as u16 };
                if let Some(key) = macos_to_evdev(cg_keycode) {
                    let pressed = event_type == ffi::kCGEventKeyDown;
                    let forward = {
                        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                        inner.keys.on_captured_key(key, pressed)
                    };
                    if !forward {
                        // Orphan KeyUp for a key pressed locally before crossing: pass through to macOS.
                        return event;
                    }
                    self.tx.send(LocalEvent::Input(vec![Msg::Key { key, pressed }]));
                }
                ptr::null_mut()
            }

            ffi::kCGEventFlagsChanged => {
                let cg_keycode = unsafe { ffi::CGEventGetIntegerValueField(event, ffi::kCGKeyboardEventKeycode) as u16 };
                let flags = unsafe { ffi::CGEventGetFlags(event) };

                let (key_evs, mods_msg, release_hit) = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    let (key_evs, mods_msg) = inner.modifiers.handle_flags_changed(cg_keycode, flags);
                    let release_hit = inner.modifiers.is_release_combo_active();
                    (key_evs, mods_msg, release_hit)
                };

                if release_hit {
                    if capturing {
                        self.restore_local(None);
                    }
                    self.tx.send(LocalEvent::ReleaseHotkey);
                    return if capturing { ptr::null_mut() } else { event };
                }

                if capturing {
                    let mut batch = Vec::with_capacity(key_evs.len() + 1);
                    for (key, pressed) in key_evs {
                        batch.push(Msg::Key { key, pressed });
                    }
                    batch.push(mods_msg);
                    self.tx.send(LocalEvent::Input(batch));
                    ptr::null_mut()
                } else {
                    event
                }
            }

            _ => event,
        }
    }
}

fn any_local_mouse_button_down() -> bool {
    unsafe {
        for btn in 0..5u32 {
            if ffi::CGEventSourceButtonState(ffi::kCGEventSourceStateCombinedSessionState, btn) {
                return true;
            }
        }
    }
    false
}

fn read_mouse_deltas(event: ffi::CGEventRef) -> (f64, f64) {
    unsafe {
        let ddx = ffi::CGEventGetDoubleValueField(event, ffi::kCGMouseEventDeltaX);
        let ddy = ffi::CGEventGetDoubleValueField(event, ffi::kCGMouseEventDeltaY);
        let dx = if ddx.is_finite() && ddx != 0.0 {
            ddx
        } else {
            ffi::CGEventGetIntegerValueField(event, ffi::kCGMouseEventDeltaX) as f64
        };
        let dy = if ddy.is_finite() && ddy != 0.0 {
            ddy
        } else {
            ffi::CGEventGetIntegerValueField(event, ffi::kCGMouseEventDeltaY) as f64
        };
        (dx, dy)
    }
}

extern "C" fn event_tap_callback(
    _proxy: ffi::CGEventTapProxy,
    event_type: ffi::CGEventType,
    event: ffi::CGEventRef,
    user_info: *mut c_void,
) -> ffi::CGEventRef {
    if user_info.is_null() {
        return event;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let state = unsafe { &*(user_info as *const SharedTap) };
        state.handle_event(event_type, event)
    }));
    match result {
        Ok(ev) => ev,
        Err(_) => {
            let state = unsafe { &*(user_info as *const SharedTap) };
            state.restore_local(None);
            event
        }
    }
}

pub struct MacCapture {
    shared: Arc<SharedTap>,
    run_loop_ptr: AtomicUsize,
    thread: Option<JoinHandle<()>>,
}

impl MacCapture {
    pub fn start(active_edges: Vec<Side>) -> Result<(Self, Receiver<LocalEvent>, UnixStream), String> {
        let (wake_tx, wake_rx) = UnixStream::pair().map_err(|e| format!("UnixStream::pair: {e}"))?;
        wake_tx.set_nonblocking(true).map_err(|e| e.to_string())?;
        wake_rx.set_nonblocking(true).map_err(|e| e.to_string())?;

        let (tx, rx) = mpsc::channel();
        let desktop = VirtualDesktop::query().unwrap_or_else(|_| VirtualDesktop::from_displays(Vec::new()));
        let shared = Arc::new(SharedTap {
            tx: LocalTx { tx, wake: Arc::new(wake_tx) },
            capturing: AtomicBool::new(false),
            controlled: AtomicBool::new(false),
            cursor_hidden: AtomicBool::new(false),
            mouse_disassociated: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            tap_port_ptr: AtomicUsize::new(0),
            inner: Mutex::new(TapInner {
                active_edges,
                modifiers: ModifierCaptureState::new(),
                scroll_gesture: ScrollGestureTracker::new(),
                buttons: ButtonCaptureGate::new(),
                keys: KeyCaptureGate::new(),
                last_edge_hit: None,
                desktop,
                desktop_refreshed: Instant::now(),
            }),
        });

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<usize, String>>(1);
        let shared_thread = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("reach-macos-eventtap".into())
            .spawn(move || {
                let mask = ffi::cg_event_mask_bit(ffi::kCGEventMouseMoved)
                    | ffi::cg_event_mask_bit(ffi::kCGEventLeftMouseDown)
                    | ffi::cg_event_mask_bit(ffi::kCGEventLeftMouseUp)
                    | ffi::cg_event_mask_bit(ffi::kCGEventLeftMouseDragged)
                    | ffi::cg_event_mask_bit(ffi::kCGEventRightMouseDown)
                    | ffi::cg_event_mask_bit(ffi::kCGEventRightMouseUp)
                    | ffi::cg_event_mask_bit(ffi::kCGEventRightMouseDragged)
                    | ffi::cg_event_mask_bit(ffi::kCGEventOtherMouseDown)
                    | ffi::cg_event_mask_bit(ffi::kCGEventOtherMouseUp)
                    | ffi::cg_event_mask_bit(ffi::kCGEventOtherMouseDragged)
                    | ffi::cg_event_mask_bit(ffi::kCGEventScrollWheel)
                    | ffi::cg_event_mask_bit(ffi::kCGEventKeyDown)
                    | ffi::cg_event_mask_bit(ffi::kCGEventKeyUp)
                    | ffi::cg_event_mask_bit(ffi::kCGEventFlagsChanged);

                let user_info = Arc::as_ptr(&shared_thread) as *mut c_void;

                unsafe {
                    let tap = ffi::CGEventTapCreate(
                        ffi::kCGSessionEventTap,
                        ffi::kCGHeadInsertEventTap,
                        ffi::kCGEventTapOptionDefault,
                        mask,
                        event_tap_callback,
                        user_info,
                    );
                    let Some(tap) = ffi::CfOwned::from_raw(tap) else {
                        let _ = ready_tx.send(Err(
                            "CGEventTapCreate returned null — run `reach permissions` and enable Accessibility & Input Monitoring in System Settings -> Privacy & Security".into(),
                        ));
                        return;
                    };

                    let source = ffi::CFMachPortCreateRunLoopSource(ptr::null(), tap.as_ptr(), 0);
                    let Some(source) = ffi::CfOwned::from_raw(source) else {
                        ffi::CFMachPortInvalidate(tap.as_ptr());
                        let _ = ready_tx.send(Err("CFMachPortCreateRunLoopSource returned null".into()));
                        return;
                    };

                    shared_thread.tap_port_ptr.store(tap.as_ptr() as usize, Ordering::Release);
                    let rl = ffi::CFRunLoopGetCurrent();
                    ffi::CFRetain(rl as ffi::CFTypeRef);
                    ffi::CFRunLoopAddSource(rl, source.as_ptr(), ffi::kCFRunLoopCommonModes);
                    ffi::CGEventTapEnable(tap.as_ptr(), true);

                    let _ = ready_tx.send(Ok(rl as usize));

                    while !shared_thread.stop_requested.load(Ordering::Acquire) {
                        if !ffi::CGEventTapIsEnabled(tap.as_ptr()) {
                            debug!("CGEventTap watchdog detected disabled tap; re-enabling");
                            ffi::CGEventTapEnable(tap.as_ptr(), true);
                        }
                        ffi::CFRunLoopRunInMode(ffi::kCFRunLoopDefaultMode, 0.25, 0);
                    }

                    ffi::CGEventTapEnable(tap.as_ptr(), false);
                    shared_thread.tap_port_ptr.store(0, Ordering::Release);
                    ffi::CFRunLoopRemoveSource(rl, source.as_ptr(), ffi::kCFRunLoopCommonModes);
                    ffi::CFMachPortInvalidate(tap.as_ptr());
                    shared_thread.restore_local(None);
                }
            })
            .map_err(|e| format!("failed to spawn CGEventTap thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(rl_addr)) => Ok((
                Self {
                    shared,
                    run_loop_ptr: AtomicUsize::new(rl_addr),
                    thread: Some(handle),
                },
                rx,
                wake_rx,
            )),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err("CGEventTap thread exited before signaling readiness".into())
            }
        }
    }

    pub fn set_active_edges(&self, edges: Vec<Side>) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.active_edges = edges;
    }

    pub fn start_capture(&self) -> bool {
        self.shared.start_capture()
    }

    /// Return the current XKB modifier state seeded/tracked in the capture tap.
    pub fn current_modifiers_msg(&self) -> Msg {
        let inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.modifiers.xkb_modifiers_msg()
    }

    pub fn next_scroll_stop_deadline(&self) -> Option<Instant> {
        let inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.scroll_gesture.next_stop_deadline()
    }

    pub fn flush_pending_scroll_stop(&self, now: Instant) -> Vec<Msg> {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.scroll_gesture.flush_pending_stop(now)
    }

    pub fn stop_capture(&self, warp: Option<(Side, f32)>) {
        self.shared.restore_local(warp);
    }

    pub fn set_controlled(&self, controlled: bool) {
        self.shared.controlled.store(controlled, Ordering::SeqCst);
        if !controlled {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.last_edge_hit = Some(Instant::now());
        }
    }

    pub fn stop(&mut self) {
        self.shared.stop_requested.store(true, Ordering::SeqCst);
        self.shared.restore_local(None);

        let rl_ptr = self.run_loop_ptr.swap(0, Ordering::SeqCst) as ffi::CFRunLoopRef;
        if !rl_ptr.is_null() {
            unsafe {
                ffi::CFRunLoopStop(rl_ptr);
                ffi::CFRelease(rl_ptr as ffi::CFTypeRef);
            }
        }

        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_cursor_hide_and_show_works_across_cycles() {
        let prop_err = ffi::enable_background_cursor_control();
        assert_eq!(prop_err, ffi::kCGErrorSuccess);

        for cycle in 0..2 {
            thread::spawn(|| {
                assert_eq!(unsafe { ffi::CGDisplayHideCursor(ffi::CGMainDisplayID()) }, ffi::kCGErrorSuccess);
            })
            .join()
            .unwrap();
            assert_eq!(unsafe { ffi::CGCursorIsVisible() }, 0, "hidden on cycle {cycle}");

            thread::spawn(|| {
                assert_eq!(unsafe { ffi::CGDisplayShowCursor(ffi::CGMainDisplayID()) }, ffi::kCGErrorSuccess);
            })
            .join()
            .unwrap();

            let deadline = Instant::now() + Duration::from_millis(500);
            while Instant::now() < deadline && unsafe { ffi::CGCursorIsVisible() } == 0 {
                thread::sleep(Duration::from_millis(10));
            }
            assert_ne!(unsafe { ffi::CGCursorIsVisible() }, 0, "visible on cycle {cycle}");
        }
    }

    #[test]
    fn button_gate_blocks_mid_drag_edge_and_passes_orphan_mouse_up() {
        use crate::macos::keys::btn;
        let mut gate = ButtonCaptureGate::new();
        assert!(!gate.has_local_drag());

        // Local drag starts -> blocks edge crossing
        gate.on_local_button(btn::BTN_LEFT, true);
        assert!(gate.has_local_drag());

        // If capture somehow starts while left button was pressed locally,
        // the orphan MouseUp MUST NOT be swallowed or forwarded!
        gate.reset_captured();
        assert!(!gate.on_captured_button(btn::BTN_LEFT, false));
        assert!(!gate.has_local_drag());

        // Normal press & release while capturing ARE forwarded & swallowed
        assert!(gate.on_captured_button(btn::BTN_RIGHT, true));
        assert!(gate.on_captured_button(btn::BTN_RIGHT, false));
    }

    #[test]
    fn key_gate_passes_orphan_pre_capture_key_up_to_macos() {
        use crate::macos::keys::evdev;
        let mut gate = KeyCaptureGate::new();

        // Key held before crossing onto Linux -> orphan KeyUp must pass through to macOS
        assert!(!gate.on_captured_key(evdev::KEY_A, false));

        // Normal key press + release while capturing ARE forwarded & swallowed
        assert!(gate.on_captured_key(evdev::KEY_B, true));
        assert!(gate.on_captured_key(evdev::KEY_B, false));
        // Duplicate release passes through
        assert!(!gate.on_captured_key(evdev::KEY_B, false));
    }

    #[test]
    fn event_tap_starts_and_stops_cleanly_when_trusted() {
        if !unsafe { ffi::AXIsProcessTrusted() && ffi::CGPreflightListenEventAccess() } {
            return;
        }
        for _ in 0..2 {
            let (mut cap, _rx, _wake) = MacCapture::start(vec![Side::Right]).expect("CGEventTap should start");
            cap.set_controlled(true);
            cap.set_controlled(false);
            cap.stop();
        }
    }
}
