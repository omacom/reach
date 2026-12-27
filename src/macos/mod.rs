//! Native macOS backend for Reach (CoreGraphics + AppKit/NSPasteboard + ImageIO).

mod capture;
mod clipboard;
mod ffi;
mod inject;
mod keys;
mod topology;
mod xkb;

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::clip::{self, Tag};
use crate::config::{self, Arrangement, Config, Save};
use crate::core::{Action, Core, Side};
use crate::events::{self, Event, EventTx};
use crate::macos::capture::{LocalEvent, MacCapture};
use crate::macos::clipboard::MacClipboard;
use crate::macos::inject::MacInject;
use crate::macos::topology::{VirtualDesktop, cursor_position};
use crate::net::Net;
use crate::proto::{Entries, Msg};
use crate::{debug, info};

const SAVE_RETRY: Duration = Duration::from_secs(10);

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: i32) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    SHUTDOWN.store(false, Ordering::SeqCst);
    unsafe {
        let _ = signal(SIGINT, on_signal);
        let _ = signal(SIGTERM, on_signal);
    }
}

fn unix_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn drain_stream(stream: &mut UnixStream) {
    let mut buf = [0u8; 256];
    while matches!(stream.read(&mut buf), Ok(n) if n > 0) {}
}

fn save(arrangement: &Arrangement, mode: Save) -> bool {
    match config::save_arrangement(&Config::path(), arrangement, mode) {
        Ok(_) => true,
        Err(e) => {
            info!("couldn't save the arrangement: {e} (will try again)");
            false
        }
    }
}

fn log_arrangement(config: &Config) {
    let layout = &config.layout;
    if !config.is_arranged() {
        info!("running as {}, waiting for an arrangement (run `reach arrange <mac> <omarchy>`)", config.my_name());
        return;
    }
    let sides: Vec<String> = layout
        .my_edges()
        .iter()
        .map(|s| format!("{} on the {s:?}", config.name(layout.neighbor(&layout.me, *s).unwrap())))
        .collect();
    info!("running as {} with {}", config.my_name(), sides.join(" and "));
}

struct MacApp {
    config: Config,
    core: Core,
    net: Net,
    events: EventTx,
    capture: MacCapture,
    inject: MacInject,
    clipboard: MacClipboard,
    peer_tags: HashMap<String, Tag>,
    nearby: Option<thread::Thread>,
    edges_dirty: bool,
}

impl MacApp {
    fn send(&self, to: &str, msg: Msg) {
        if !self.net.send(to, msg) {
            debug!("dropped message to {}: not connected", self.config.name(to));
        }
    }

    fn active_edges(&self) -> Vec<Side> {
        self.core
            .layout
            .my_edges()
            .into_iter()
            .filter(|&side| {
                self.core
                    .layout
                    .neighbor(&self.core.layout.me, side)
                    .is_some_and(|n| self.core.is_connected(n))
            })
            .collect()
    }

    fn sync_edges(&mut self) {
        if !self.edges_dirty {
            return;
        }
        self.edges_dirty = false;
        self.capture.set_active_edges(self.active_edges());
    }

    fn handle_event(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::PeerUp(name) => {
                self.core.peer_up(&name);
                self.edges_dirty = true;
                let a = self.config.arrangement.clone();
                self.send(&name, Msg::Arrangement { stamp: a.stamp, screens: a.screens });
            }
            Event::ConfigChanged => {
                self.reload(now);
                if let Some(nearby) = &self.nearby {
                    nearby.unpark();
                }
            }
            Event::PeerDown(name) => {
                self.peer_tags.remove(&name);
                self.edges_dirty = true;
                let actions = self.core.peer_down(&name, now);
                self.apply(actions);
            }
            Event::Net(from, msg) => self.on_message(&from, msg, now),
            Event::ClipboardRead { to, tag, entries } => {
                if self.clipboard.current_tag().as_ref() == Some(&tag) {
                    self.send_clipboard(&to, tag, entries);
                }
            }
            Event::Monitors => self.edges_dirty = true,
            Event::Circle(_circle) => {
                self.reload(now);
            }
        }
    }

    fn handle_local(&mut self, ev: LocalEvent) {
        let now = Instant::now();
        match ev {
            LocalEvent::EdgeHit { side, y } => {
                let actions = self.core.edge(side, y, now);
                self.apply(actions);
            }
            LocalEvent::Input(msgs) => {
                if let Some(target) = self.core.controlling().map(str::to_string) {
                    for msg in msgs {
                        self.send(&target, msg);
                    }
                }
            }
            LocalEvent::ReleaseHotkey => {
                info!("release hotkey pressed — restoring local input");
                let actions = self.core.release(now);
                self.apply(actions);
            }
        }
    }

    fn on_message(&mut self, from: &str, msg: Msg, now: Instant) {
        match msg {
            Msg::Motion { .. }
            | Msg::Button { .. }
            | Msg::Axis { .. }
            | Msg::AxisValue120 { .. }
            | Msg::AxisSource { .. }
            | Msg::AxisStop { .. }
            | Msg::Frame
            | Msg::Keymap { .. }
            | Msg::Key { .. }
            | Msg::Modifiers { .. } => {
                if self.core.controlled_by() == Some(from) {
                    let edges = self.core.layout.my_edges();
                    if let Some((side, y)) = self.inject.inject(msg, &edges) {
                        let actions = self.core.edge(side, y, now);
                        self.apply(actions);
                    }
                }
            }
            Msg::Clipboard { origin, seq, entries } => self.receive_clipboard(from, Tag { origin, seq }, entries),
            Msg::Arrangement { stamp, screens } => self.receive_arrangement(from, Arrangement { stamp, screens }, now),
            Msg::Hello { .. } | Msg::Ping => {}
            control => {
                let actions = self.core.message(from, control, now);
                self.apply(actions);
            }
        }
    }

    fn receive_arrangement(&mut self, from: &str, theirs: Arrangement, now: Instant) {
        if !theirs.supersedes(&self.config.arrangement) {
            return;
        }
        let config = self.config.with_arrangement(theirs);
        info!("taking the arrangement from {}: {}", self.config.name(from), config.describe());
        if !save(&config.arrangement, Save::IfNewer) {
            self.retry_save();
        }
        self.apply_config(config, false, now);
    }

    fn reload(&mut self, now: Instant) {
        let mut config = match Config::load() {
            Ok(config) => config,
            Err(e) => {
                info!("keeping the row as it is: {e}");
                Config::new(self.config.arrangement.clone(), crate::ring::load())
            }
        };
        if self.config.arrangement.supersedes(&config.arrangement) {
            config = config.with_arrangement(self.config.arrangement.clone());
            if !save(&config.arrangement, Save::IfNewer) {
                self.retry_save();
            }
        }
        self.apply_config(config, true, now);
    }

    fn retry_save(&self) {
        let events = self.events.clone();
        thread::spawn(move || {
            thread::sleep(SAVE_RETRY);
            events.send(Event::ConfigChanged);
        });
    }

    fn apply_config(&mut self, config: Config, here: bool, now: Instant) {
        let changed = config.arrangement != self.config.arrangement || config.layout != self.config.layout;
        self.net.set_config(config.clone(), here);
        self.config = config;
        if !changed {
            return;
        }
        let actions = self.core.reset(now);
        self.apply(actions);
        self.core.layout = self.config.layout.clone();
        self.edges_dirty = true;
        log_arrangement(&self.config);
        let a = self.config.arrangement.clone();
        for peer in self.net.connected() {
            self.send(&peer, Msg::Arrangement { stamp: a.stamp, screens: a.screens.clone() });
        }
    }

    fn apply(&mut self, actions: Vec<Action>) {
        // If a StopCapture is immediately followed by Warp, combine them so we
        // warp cleanly BEFORE re-associating and showing the cursor.
        let mut i = 0;
        while i < actions.len() {
            let action = &actions[i];
            match action {
                Action::BeginControlled { keymap } => debug!("BeginControlled ({} bytes of keymap)", keymap.len()),
                other => debug!("{other:?}"),
            }
            match action {
                Action::StartCapture => {
                    self.capture.set_controlled(false);
                    if !self.capture.start_capture() {
                        info!("failed to start macOS capture — staying on local screen");
                        // Recover Core cleanly to Idle without sending Msg::Enter to the peer.
                        let _ = self.core.release(Instant::now());
                        self.capture.stop_capture(None);
                        break;
                    }
                }
                Action::StopCapture => {
                    if let Some(Action::Warp { side, y }) = actions.get(i + 1) {
                        self.capture.stop_capture(Some((*side, *y)));
                        i += 2;
                        continue;
                    }
                    self.capture.stop_capture(None);
                }
                Action::Warp { side, y } => {
                    if self.core.controlled_by().is_some() {
                        self.inject.warp(*side, *y);
                    } else {
                        self.capture.stop_capture(Some((*side, *y)));
                    }
                }
                Action::Send { to, msg } => self.send(to, msg.clone()),
                Action::Enter { to, session, side, y } => {
                    info!("input now goes to {}", self.config.name(to));
                    // Sending empty keymap tells stock Omarchy `reach` to use its own Hyprland XKB layout.
                    self.send(to, Msg::Enter { session: *session, side: *side, y: *y, keymap: vec![] });
                    // Immediately sync any modifiers already held during the edge crossing (e.g. Shift).
                    let mods = self.capture.current_modifiers_msg();
                    if matches!(mods, Msg::Modifiers { depressed, locked, .. } if depressed != 0 || locked != 0) {
                        self.send(to, mods);
                    }
                }
                Action::BeginControlled { keymap } => {
                    self.capture.set_controlled(true);
                    self.inject.begin_controlled(keymap);
                }
                Action::EndControlled => {
                    self.inject.end_controlled();
                    self.capture.set_controlled(false);
                }
                Action::PushClipboard { to } => self.push_clipboard(to.clone()),
            }
            i += 1;
        }
    }

    fn push_clipboard(&mut self, to: String) {
        let Some(tag) = self.clipboard.refresh_local_tag() else { return };
        if self.peer_tags.get(&to) == Some(&tag) {
            return;
        }
        self.peer_tags.insert(to.clone(), tag.clone());

        if let Some(entries) = self.clipboard.own_entries_for(&tag) {
            self.send_clipboard(&to, tag, entries);
            return;
        }

        let events = self.events.clone();
        thread::spawn(move || match clipboard::read_entries() {
            Ok((_, entries)) if !entries.is_empty() && clip::accept(&entries) => {
                events.send(Event::ClipboardRead { to, tag, entries });
            }
            Ok(_) => {}
            Err(e) => debug!("couldn't read macOS clipboard: {e}"),
        });
    }

    fn send_clipboard(&self, to: &str, tag: Tag, entries: Entries) {
        let size = entries.iter().map(|(_, d)| d.len()).sum();
        debug!("sending clipboard ({size} bytes) to {}", self.config.name(to));
        self.net.send_clipboard(to, Msg::Clipboard { origin: tag.origin, seq: tag.seq, entries }, size);
    }

    fn receive_clipboard(&mut self, from: &str, tag: Tag, entries: Entries) {
        if self
            .clipboard
            .current_tag()
            .is_some_and(|t| t.origin == tag.origin && t.seq > tag.seq)
        {
            return;
        }
        self.peer_tags.insert(from.to_string(), tag.clone());
        if self.clipboard.current_tag().as_ref() == Some(&tag) || !clip::accept(&entries) {
            return;
        }
        if let Err(e) = self.clipboard.apply_remote(tag, entries) {
            debug!("couldn't apply remote clipboard on macOS: {e}");
        }
    }
}

pub fn run(config: Config) -> Result<(), String> {
    let _only = crate::ring::only_one()?;
    install_signal_handlers();

    let (events, mut rx) = events::channel().map_err(|e| e.to_string())?;
    let net = Net::start(config.clone(), events.clone(), crate::ring::Circle)
        .map_err(|e| format!("can't listen for other machines: {e}"))?;

    let (capture, local_rx, mut local_wake): (MacCapture, Receiver<LocalEvent>, UnixStream) =
        MacCapture::start(Vec::new())?;

    crate::watch::file(&Config::path(), events.clone());
    crate::watch::file(&crate::ring::path(), events.clone());
    events.send(Event::ConfigChanged);
    let nearby = Some(crate::nearby::watch(events.clone()));

    let millis = unix_millis();
    let me = config.layout.me.clone();
    let mut app = MacApp {
        core: Core::new(config.layout.clone(), millis as u32),
        config,
        net,
        events,
        capture,
        inject: MacInject::new(),
        clipboard: MacClipboard::new(me, millis),
        peer_tags: HashMap::new(),
        nearby,
        edges_dirty: true,
    };

    log_arrangement(&app.config);
    info!("hold left Ctrl+Shift+Alt+Cmd to pull input back to this machine");

    // Default 250ms poll timeout guarantees prompt exit on SIGINT/SIGTERM while
    // tightening dynamically to pending 25ms AxisStop deadlines for trackpad flicks.
    let base_timeout = Duration::from_millis(250);

    while !SHUTDOWN.load(Ordering::Acquire) {
        while let Ok(ev) = local_rx.try_recv() {
            app.handle_local(ev);
        }
        let now = Instant::now();
        let stop_msgs = app.capture.flush_pending_scroll_stop(now);
        if !stop_msgs.is_empty() {
            app.handle_local(LocalEvent::Input(stop_msgs));
        }
        while let Ok(ev) = rx.rx.try_recv() {
            app.handle_event(ev);
        }
        app.sync_edges();

        let wait_dur = app
            .capture
            .next_scroll_stop_deadline()
            .map(|d| d.saturating_duration_since(Instant::now()).min(base_timeout))
            .unwrap_or(base_timeout);
        let timeout = Timespec {
            tv_sec: wait_dur.as_secs() as _,
            tv_nsec: wait_dur.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&local_wake, PollFlags::IN), PollFd::new(&rx.wake, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(format!("poll: {e}")),
        }
        drain_stream(&mut local_wake);
        rx.drain_wake();
    }

    info!("shutting down cleanly — restoring local cursor and releasing synthetic inputs");
    let actions = app.core.reset(Instant::now());
    app.apply(actions);
    app.inject.end_controlled();
    app.capture.stop();
    Ok(())
}

pub fn check(config: &Config) -> Result<(), String> {
    let ax_ok = unsafe { ffi::AXIsProcessTrusted() };
    let listen_ok = unsafe { ffi::CGPreflightListenEventAccess() };
    let post_ok = unsafe { ffi::CGPreflightPostEventAccess() };

    println!("accessibility: {}", if ax_ok { "ok (AXIsProcessTrusted = true)" } else { "MISSING" });
    println!("input monitoring: {}", if listen_ok { "ok (CGPreflightListenEventAccess = true)" } else { "MISSING" });
    println!("event posting: {}", if post_ok { "ok (CGPreflightPostEventAccess = true)" } else { "MISSING" });

    let vd = VirtualDesktop::query()?;
    for (idx, d) in vd.displays.iter().enumerate() {
        println!(
            "display {} (id={}): {:.0}x{:.0} at {:.0},{:.0} scale={:.1}{}",
            idx + 1,
            d.id,
            d.bounds.width,
            d.bounds.height,
            d.bounds.x,
            d.bounds.y,
            d.scale,
            if d.is_primary { " [primary]" } else { "" }
        );
    }
    let pos = cursor_position()?;
    println!("cursor: ({:.1}, {:.1})", pos.x, pos.y);

    match clipboard::probe() {
        Ok((cc, types)) => {
            println!("clipboard: NSPasteboard ok (changeCount={cc}, {} types; text/plain + image/png + TIFF->PNG)", types.len());
        }
        Err(e) => println!("clipboard: unavailable ({e})"),
    }

    if !ax_ok || !listen_ok || !post_ok {
        return Err(
            "macOS Accessibility and Input Monitoring permissions are required — run `reach permissions` or grant them in System Settings -> Privacy & Security".into(),
        );
    }

    // Verify CGEventTap can actually be created and torn down cleanly without hiding cursor.
    let (mut cap, _rx, _wake) = MacCapture::start(config.layout.my_edges())?;
    cap.stop();
    println!("event tap: ok");
    Ok(())
}

pub fn request_permissions() -> Result<(), String> {
    let ax_ok = ffi::prompt_accessibility_permission();
    let listen_ok = unsafe { ffi::CGRequestListenEventAccess() };
    let post_ok = unsafe { ffi::CGRequestPostEventAccess() };

    println!("Accessibility (AXIsProcessTrusted): {}", if ax_ok { "granted" } else { "prompted / not yet granted" });
    println!("Input Monitoring (CGRequestListenEventAccess): {}", if listen_ok { "granted" } else { "prompted / not yet granted" });
    println!("Event Posting (CGRequestPostEventAccess): {}", if post_ok { "granted" } else { "prompted / not yet granted" });

    if !ax_ok || !listen_ok || !post_ok {
        println!();
        println!("Open System Settings -> Privacy & Security and enable your terminal or Reach.app under:");
        println!("  1. Accessibility");
        println!("  2. Input Monitoring");
        println!("Then restart your terminal (or run `reach service install`) and verify with `reach check`.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::core::{Action, Core, Layout, Role, Side};
    use std::time::{Duration, Instant};

    #[test]
    fn failed_capture_recovers_core_to_idle_so_next_edge_works() {
        let layout = Layout { screens: vec!["mac".into(), "omarchy".into()], me: "mac".into() };
        let mut core = Core::new(layout, 1);
        core.peer_up("omarchy");
        let t0 = Instant::now();

        let actions = core.edge(Side::Right, 0.5, t0);
        assert!(matches!(actions.first(), Some(Action::StartCapture)));
        assert!(matches!(core.role(), Role::Controlling { .. }));

        // Simulate StartCapture failing: release Core immediately without sending Enter
        let _ = core.release(t0);
        assert_eq!(core.role(), &Role::Idle);

        // After settle window, crossing again succeeds!
        let next = core.edge(Side::Right, 0.5, t0 + Duration::from_millis(300));
        assert!(matches!(next.first(), Some(Action::StartCapture)));
        assert!(matches!(core.role(), Role::Controlling { .. }));
    }
}
