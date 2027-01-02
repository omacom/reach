//! The Wayland side of Reach.
//!
//! - Edges: a 1px transparent overlay strip on each screen edge that leads
//!   to another machine. The cursor touching one is what starts a crossing.
//! - Capture: while controlling another machine, the pointer is locked to
//!   the strip, the keyboard is grabbed (with Hyprland's shortcuts
//!   inhibited), and relative motion, buttons, scroll and keys are forwarded.
//! - Injection: while controlled, forwarded input is replayed through a
//!   virtual pointer and a virtual keyboard carrying the sender's keymap.
//! - Clipboard: wlr data-control, read and set without needing focus.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::fs::MemfdFlags;
use rustix::pipe::PipeFlags;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, backend::WaylandError, delegate_noop, event_created_child,
};
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1;
use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1;
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_locked_pointer_v1::ZwpLockedPointerV1;
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1::{
    self, ZwpPointerConstraintsV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::{self, ZwpRelativePointerV1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1};
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{self, ZwlrLayerShellV1};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

use crate::clip::{self, Tag};
use crate::config::{self, Arrangement, Config, Save};
use crate::core::{Action, Core, Side};
use crate::events::{self, Event, EventTx};
use crate::hypr::{self, Hypr};
use crate::net::Net;
use crate::proto::{Entries, Msg};
use crate::{debug, info};

/// Hold all four of these (left Ctrl, Shift, Alt, Super) to snap input back
/// to this machine, whatever the other side is doing.
const RELEASE_KEYS: [u32; 4] = [29, 42, 56, 125];

struct Output {
    global: u32,
    wl: WlOutput,
    name: Option<String>,
}

struct Edge {
    id: u64,
    side: Side,
    output: Option<String>,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    buffer: Option<WlBuffer>,
    size: (u32, u32),
}

struct Capture {
    edge: u64,
    lock: ZwpLockedPointerV1,
    inhibitor: ZwpKeyboardShortcutsInhibitorV1,
}

#[derive(Default)]
pub struct OfferMimes(Mutex<Vec<String>>);

pub struct SourceData {
    entries: Entries,
}

struct Globals {
    compositor: WlCompositor,
    shm: WlShm,
    seat: WlSeat,
    layer_shell: ZwlrLayerShellV1,
    constraints: ZwpPointerConstraintsV1,
    relative: ZwpRelativePointerManagerV1,
    inhibit: ZwpKeyboardShortcutsInhibitManagerV1,
    virtual_pointer: ZwlrVirtualPointerManagerV1,
    virtual_keyboard: ZwpVirtualKeyboardManagerV1,
    data_control: Option<ZwlrDataControlManagerV1>,
}

pub struct App {
    conn: Connection,
    qh: QueueHandle<App>,
    g: Globals,
    config: Config,
    core: Core,
    net: Option<Net>,
    events: EventTx,
    hypr: Hypr,
    started: Instant,

    outputs: Vec<Output>,
    pointer: Option<WlPointer>,
    relative_pointer: Option<ZwpRelativePointerV1>,
    keyboard: Option<WlKeyboard>,
    keymap: Vec<u8>,

    edges: Vec<Edge>,
    edges_dirty: bool,
    next_edge_id: u64,
    edge_hit: Option<u64>,
    enter_serial: u32,
    capture: Option<Capture>,
    held_local: HashSet<u32>,

    vptr: Option<ZwlrVirtualPointerV1>,
    vkbd: Option<ZwpVirtualKeyboardV1>,
    held_keys: HashSet<u32>,
    held_buttons: HashSet<u32>,
    v120: [i32; 2],

    device: Option<ZwlrDataControlDeviceV1>,
    selection: Option<ZwlrDataControlOfferV1>,
    clip_tag: Option<Tag>,
    clip_seq: u64,
    own: Option<(ZwlrDataControlSourceV1, Tag)>,
    peer_tags: HashMap<String, Tag>,

    circle: crate::nearby::Circle,
    nearby: Option<thread::Thread>,
    status_written: String,
    status_dirty: bool,
}

fn bind_globals(globals: &GlobalList, qh: &QueueHandle<App>) -> Result<Globals, String> {
    let mut missing = vec![];
    macro_rules! need {
        ($range:expr) => {
            match globals.bind(qh, $range, ()) {
                Ok(g) => Some(g),
                Err(e) => {
                    missing.push(e.to_string());
                    None
                }
            }
        };
    }
    let compositor = need!(4..=6);
    let shm = need!(1..=1);
    let seat = need!(5..=8);
    let layer_shell = need!(1..=4);
    let constraints = need!(1..=1);
    let relative = need!(1..=1);
    let inhibit = need!(1..=1);
    let virtual_pointer = need!(1..=2);
    let virtual_keyboard = need!(1..=1);
    if !missing.is_empty() {
        return Err(format!("the compositor is missing protocols Reach needs: {}", missing.join("; ")));
    }
    let data_control = globals.bind(qh, 1..=2, ()).ok();
    if data_control.is_none() {
        info!("the compositor has no wlr data-control; clipboard sharing is off");
    }
    Ok(Globals {
        compositor: compositor.unwrap(),
        shm: shm.unwrap(),
        seat: seat.unwrap(),
        layer_shell: layer_shell.unwrap(),
        constraints: constraints.unwrap(),
        relative: relative.unwrap(),
        inhibit: inhibit.unwrap(),
        virtual_pointer: virtual_pointer.unwrap(),
        virtual_keyboard: virtual_keyboard.unwrap(),
        data_control,
    })
}

fn unix_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Connect to Wayland, falling back to the first socket in XDG_RUNTIME_DIR
/// when WAYLAND_DISPLAY isn't set (e.g. under a bare systemd unit).
fn connect() -> Result<Connection, String> {
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty())
        && let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
    {
        let mut sockets: Vec<String> = std::fs::read_dir(dir)
            .map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
            .unwrap_or_default();
        sockets.retain(|n| n.starts_with("wayland-") && !n.ends_with(".lock"));
        sockets.sort();
        if let Some(name) = sockets.first() {
            // SAFETY: called before Reach starts any threads.
            unsafe { std::env::set_var("WAYLAND_DISPLAY", name) };
        }
    }
    Connection::connect_to_env().map_err(|e| format!("can't connect to Wayland: {e}"))
}

fn setup(config: &Config, net: Option<Net>, events: EventTx) -> Result<(App, EventQueue<App>), String> {
    let conn = connect()?;
    let (globals, queue) = registry_queue_init::<App>(&conn).map_err(|e| format!("Wayland registry: {e}"))?;
    let qh = queue.handle();
    let g = bind_globals(&globals, &qh)?;
    let hypr = Hypr::locate().map_err(|e| format!("can't talk to Hyprland: {e}"))?;

    let mut outputs = vec![];
    for global in globals.contents().clone_list() {
        if global.interface == WlOutput::interface().name {
            let wl = globals.registry().bind(global.name, global.version.min(4), &qh, global.name);
            outputs.push(Output { global: global.name, wl, name: None });
        }
    }
    let device = g.data_control.as_ref().map(|dc| dc.get_data_device(&g.seat, &qh, ()));
    let millis = unix_millis();

    let app = App {
        conn,
        qh,
        config: config.clone(),
        core: Core::new(config.layout.clone(), millis as u32),
        net,
        events,
        hypr,
        started: Instant::now(),
        outputs,
        pointer: None,
        relative_pointer: None,
        keyboard: None,
        keymap: vec![],
        edges: vec![],
        edges_dirty: true,
        next_edge_id: 0,
        edge_hit: None,
        enter_serial: 0,
        capture: None,
        held_local: HashSet::new(),
        vptr: None,
        vkbd: None,
        held_keys: HashSet::new(),
        held_buttons: HashSet::new(),
        v120: [0; 2],
        device,
        selection: None,
        clip_tag: None,
        clip_seq: millis,
        own: None,
        peer_tags: HashMap::new(),
        circle: Default::default(),
        nearby: None,
        status_written: String::new(),
        status_dirty: true,
        g,
    };
    Ok((app, queue))
}

pub fn run(config: Config) -> Result<(), String> {
    let _only = crate::ring::only_one()?;
    let (events, mut rx) = events::channel().map_err(|e| e.to_string())?;
    // Wayland first: it may set WAYLAND_DISPLAY, which must happen before any threads start.
    let conn = connect()?;
    drop(conn);
    let net = Net::start(config.clone(), events.clone(), crate::ring::Circle)
        .map_err(|e| format!("can't listen for other machines: {e}"))?;
    let (mut app, mut queue) = setup(&config, Some(net), events.clone())?;
    crate::watch::file(&Config::path(), events.clone());
    crate::watch::file(&crate::ring::path(), events.clone());
    // Anything written between loading the config and watching it would be missed.
    events.send(Event::ConfigChanged);
    app.nearby = Some(crate::nearby::watch(events.clone()));
    app.hypr.watch(events);
    queue.roundtrip(&mut app).map_err(|e| e.to_string())?;

    log_arrangement(&config);
    info!("hold left Ctrl+Shift+Alt+Super to pull input back to this machine");

    loop {
        queue.dispatch_pending(&mut app).map_err(|e| format!("Wayland: {e}"))?;
        while let Ok(event) = rx.rx.try_recv() {
            app.handle(event);
        }
        app.write_status();
        if app.edges_dirty {
            app.rebuild_edges();
        }
        // What Hyprland isn't ready to take can be a key release, so wait to send that too.
        let wanted = match app.conn.flush() {
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => PollFlags::IN | PollFlags::OUT,
            Err(e) => return Err(format!("Wayland: {e}")),
            Ok(()) => PollFlags::IN,
        };
        let Some(guard) = queue.prepare_read() else { continue };
        let wayland_ready = {
            let wl_fd = guard.connection_fd();
            let mut fds = [PollFd::new(&wl_fd, wanted), PollFd::new(&rx.wake, PollFlags::IN)];
            match poll(&mut fds, None) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(format!("poll: {e}")),
            }
            !fds[0].revents().difference(PollFlags::OUT).is_empty()
        };
        rx.drain_wake();
        if wayland_ready {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("Wayland: {e}")),
            }
        }
    }
}

/// How long to wait before trying a failed save again.
const SAVE_RETRY: std::time::Duration = std::time::Duration::from_secs(10);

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
        info!("running as {}, waiting for an arrangement (set one in the Reach panel or with `reach arrange`)", config.my_name());
        return;
    }
    let sides: Vec<String> = layout
        .my_edges()
        .iter()
        .map(|s| format!("{} on the {s:?}", config.name(layout.neighbor(&layout.me, *s).unwrap())))
        .collect();
    info!("running as {} with {}", config.my_name(), sides.join(" and "));
}

/// Exercise everything Reach needs from Hyprland without taking input or
/// touching the clipboard, and report what it found.
pub fn check(config: &Config) -> Result<(), String> {
    let (events, _rx) = events::channel().map_err(|e| e.to_string())?;
    let (mut app, mut queue) = setup(config, None, events)?;
    let rt = |app: &mut App, queue: &mut EventQueue<App>| queue.roundtrip(app).map_err(|e| format!("Wayland: {e}"));
    rt(&mut app, &mut queue)?;
    rt(&mut app, &mut queue)?;
    println!("wayland: all required protocols present");
    println!("clipboard: {}", if app.device.is_some() { "wlr data-control available" } else { "unavailable" });

    let monitors = app.hypr.monitors().map_err(|e| format!("hyprland monitors: {e}"))?;
    for m in &monitors {
        println!("monitor {}: {}x{} at {},{} (logical)", m.name, m.width, m.height, m.x, m.y);
    }
    app.rebuild_edges();
    rt(&mut app, &mut queue)?;
    for e in &app.edges {
        let to = config.layout.neighbor(&config.layout.me, e.side).map(|key| config.name(key)).unwrap_or_default();
        let output = e.output.as_deref().unwrap_or("(compositor's choice)");
        let ok = if e.buffer.is_some() { "ok" } else { "NOT CONFIGURED" };
        println!("edge {:?} -> {to}: on {output}, {}x{} px, {ok}", e.side, e.size.0, e.size.1);
    }
    if app.keymap.is_empty() {
        return Err("didn't receive a keymap from Hyprland".into());
    }
    println!("keymap: {} bytes", app.keymap.len());

    // Create (and immediately drop) the virtual devices, to make sure Hyprland accepts them.
    app.begin_controlled(vec![]);
    rt(&mut app, &mut queue)?;
    app.end_controlled();
    rt(&mut app, &mut queue)?;
    println!("virtual pointer and keyboard: ok");

    if let Some(offer) = &app.selection {
        let mimes = offer.data::<OfferMimes>().unwrap().0.lock().unwrap().clone();
        println!("clipboard offers {} types", mimes.len());
        for (offered, send_as) in clip::pick(&mimes) {
            let (read, write) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC).map_err(|e| e.to_string())?;
            offer.receive(offered.clone(), write.as_fd());
            drop(write);
            app.conn.flush().map_err(|e| format!("Wayland: {e}"))?;
            match clip::read_pipe(read, clip::MAX_BYTES, Instant::now() + clip::READ_TIMEOUT) {
                Ok(data) => println!("  would carry {offered} as {send_as}: {} bytes", data.len()),
                Err(e) => println!("  couldn't read {offered}: {e}"),
            }
        }
    } else {
        println!("clipboard is empty");
    }
    Ok(())
}

impl App {
    fn now(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    fn me(&self) -> &str {
        &self.core.layout.me
    }

    fn send(&self, to: &str, msg: Msg) {
        if let Some(net) = &self.net
            && !net.send(to, msg)
        {
            debug!("dropped message to {}: not connected", self.config.name(to));
        }
    }

    fn handle(&mut self, event: Event) {
        let now = Instant::now();
        if matches!(event, Event::PeerUp(_) | Event::PeerDown(_) | Event::Circle(_) | Event::ConfigChanged) {
            self.status_dirty = true;
        }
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
                // Something else can have been copied while this was read.
                if self.clip_tag.as_ref() == Some(&tag) {
                    self.send_clipboard(&to, tag, entries);
                }
            }
            Event::Monitors => self.edges_dirty = true,
            Event::Circle(circle) => {
                self.circle = circle;
                // In case the watch on the file missed that a machine is out.
                self.reload(now);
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
                    self.inject(msg);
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

    // ---- status for Omarchy ----

    /// Keep `$XDG_RUNTIME_DIR/reach.json` current: the row, who's
    /// connected, and which Circle machines are close by. Omarchy's Reach panel
    /// watches it, and shows itself once Circle is up and there's a machine near.
    /// Written only when it changes.
    fn write_status(&mut self) {
        if !self.status_dirty {
            return;
        }
        self.status_dirty = false;
        let connected = self.net.as_ref().map(Net::connected).unwrap_or_default();
        let mut connected: Vec<String> = connected.iter().map(|key| self.config.name(key)).collect();
        connected.sort();
        let mut circle = self.circle.clone();
        for peer in &mut circle.peers {
            peer.online |= connected.contains(&peer.name);
        }
        let status = serde_json::json!({
            "running": true,
            "me": self.config.my_name(),
            "screens": self.config.row(),
            "connected": connected,
            "circle": circle,
        })
        .to_string();
        if status == self.status_written {
            return;
        }
        let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) else { return };
        // Straight in the runtime directory, which is there before the shell
        // starts, so a watch on it sees the file appear whenever Reach starts.
        let dir = std::path::PathBuf::from(dir);
        let path = dir.join("reach.json");
        let tmp = dir.join(".reach.json.tmp");
        let written = std::fs::write(&tmp, format!("{status}\n")).and_then(|_| std::fs::rename(&tmp, &path));
        match written {
            Ok(()) => self.status_written = status,
            Err(e) => debug!("couldn't write {}: {e}", path.display()),
        }
    }

    // ---- arrangement ----

    /// A peer told us its arrangement. Adopt it if it's newer than ours: saving it
    /// rewrites the config file, and the reload that follows applies it.
    fn receive_arrangement(&mut self, from: &str, theirs: Arrangement, now: Instant) {
        if !theirs.supersedes(&self.config.arrangement) {
            return;
        }
        let config = self.config.with_arrangement(theirs);
        info!("taking the arrangement from {}: {}", self.config.name(from), config.describe());
        // Only over an older one: a newer `reach arrange` that just landed
        // stays, and the reload it caused brings it in.
        if !save(&config.arrangement, Save::IfNewer) {
            self.retry_save();
        }
        self.apply_config(config, false, now);
    }

    /// The config file or the Circle changed: take them in, but never go back to an
    /// older arrangement than the one in use. An older one on disk means our save
    /// of a newer one failed (or lost a race), so keep ours and write it again.
    fn reload(&mut self, now: Instant) {
        let mut config = match Config::load() {
            Ok(config) => config,
            Err(e) => {
                // Who's in the Circle counts all the same.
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

    /// Reload (and with it, save again) after a while: a failed save leaves the
    /// file older than the row in use, and the reload writes it back.
    fn retry_save(&self) {
        let events = self.events.clone();
        thread::spawn(move || {
            thread::sleep(SAVE_RETRY);
            events.send(Event::ConfigChanged);
        });
    }

    /// Switch to `config`, telling every connected machine if the arrangement changed.
    fn apply_config(&mut self, config: Config, here: bool, now: Instant) {
        self.status_dirty = true;
        let changed = config.arrangement != self.config.arrangement || config.layout != self.config.layout;
        if let Some(net) = &self.net {
            net.set_config(config.clone(), here);
        }
        self.config = config;
        if !changed {
            return;
        }
        // Don't carry on under a row that no longer matches.
        let actions = self.core.reset(now);
        self.apply(actions);
        self.core.layout = self.config.layout.clone();
        self.edges_dirty = true;
        log_arrangement(&self.config);
        let a = self.config.arrangement.clone();
        if let Some(net) = &self.net {
            for peer in net.connected() {
                self.send(&peer, Msg::Arrangement { stamp: a.stamp, screens: a.screens.clone() });
            }
        }
    }

    fn apply(&mut self, actions: Vec<Action>) {
        for action in actions {
            match &action {
                // Dictation makes up a keymap from what it types, so keep that out of the log.
                Action::BeginControlled { keymap } => debug!("BeginControlled ({} bytes of keymap)", keymap.len()),
                action => debug!("{action:?}"),
            }
            match action {
                Action::StartCapture => self.start_capture(),
                Action::StopCapture => self.stop_capture(),
                // Warping goes over Hyprland IPC, which can overtake requests still in flight on
                // the Wayland socket (like dropping a pointer lock). Wait for a sync to come back
                // so Hyprland has seen everything before it, then warp.
                Action::Warp { side, y } => {
                    self.conn.display().sync(&self.qh, (side, y));
                }
                Action::Send { to, msg } => self.send(&to, msg),
                Action::Enter { to, session, side, y } => {
                    info!("input now goes to {}", self.config.name(&to));
                    self.send(&to, Msg::Enter { session, side, y, keymap: self.keymap.clone() });
                }
                Action::BeginControlled { keymap } => self.begin_controlled(keymap),
                Action::EndControlled => self.end_controlled(),
                Action::PushClipboard { to } => self.push_clipboard(to),
            }
        }
    }

    // ---- edges ----

    fn rebuild_edges(&mut self) {
        if self.capture.is_some() {
            return; // Rebuilding would drop the pointer lock; try again after.
        }
        self.edges_dirty = false;
        for e in self.edges.drain(..) {
            e.layer.destroy();
            e.surface.destroy();
            if let Some(b) = e.buffer {
                b.destroy();
            }
        }
        let monitors = self.hypr.monitors().unwrap_or_else(|e| {
            info!("couldn't read monitors from Hyprland: {e}");
            vec![]
        });
        for side in self.core.layout.my_edges() {
            // No strip toward a machine that isn't there (except when just checking).
            let neighbor = self.core.layout.neighbor(&self.core.layout.me, side).unwrap_or_default();
            if self.net.is_some() && !self.core.is_connected(neighbor) {
                continue;
            }
            let monitor = hypr::edge_monitor(&monitors, side).map(|m| m.name.clone());
            let output = monitor
                .as_ref()
                .and_then(|name| self.outputs.iter().find(|o| o.name.as_ref() == Some(name)))
                .map(|o| o.wl.clone());
            let surface = self.g.compositor.create_surface(&self.qh, ());
            self.next_edge_id += 1;
            let id = self.next_edge_id;
            let layer = self.g.layer_shell.get_layer_surface(
                &surface,
                output.as_ref(),
                zwlr_layer_shell_v1::Layer::Overlay,
                "reach".into(),
                &self.qh,
                id,
            );
            use zwlr_layer_surface_v1::Anchor;
            let outer = if side == Side::Left { Anchor::Left } else { Anchor::Right };
            layer.set_anchor(Anchor::Top | Anchor::Bottom | outer);
            layer.set_size(1, 0);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            surface.commit();
            let output = if output.is_some() { monitor } else { None };
            debug!("edge {side:?} on {output:?}");
            self.edges.push(Edge { id, side, output, surface, layer, buffer: None, size: (0, 0) });
        }
    }

    fn configure_edge(&mut self, id: u64, width: u32, height: u32) {
        let (shm, qh) = (&self.g.shm, &self.qh);
        let Some(e) = self.edges.iter_mut().find(|e| e.id == id) else { return };
        let size = (width.max(1), height.max(1));
        if e.size != size || e.buffer.is_none() {
            if let Some(b) = e.buffer.take() {
                b.destroy();
            }
            e.buffer = transparent_buffer(shm, qh, size.0, size.1);
            e.size = size;
        }
        if let Some(b) = &e.buffer {
            e.surface.attach(Some(b), 0, 0);
            e.surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        }
        e.surface.commit();
    }

    fn on_edge(&mut self, surface: &WlSurface, serial: u32, y: f64) {
        self.enter_serial = serial;
        let Some(e) = self.edges.iter().find(|e| &e.surface == surface) else { return };
        let frac = if e.size.1 > 1 { (y / (e.size.1 - 1) as f64) as f32 } else { 0.5 };
        let side = e.side;
        self.edge_hit = Some(e.id);
        let actions = self.core.edge(side, frac.clamp(0.0, 1.0), Instant::now());
        self.apply(actions);
    }

    // ---- capture (controlling another machine) ----

    fn start_capture(&mut self) {
        let Some(edge) = self.edge_hit.and_then(|id| self.edges.iter().find(|e| e.id == id)) else { return };
        let Some(pointer) = &self.pointer else { return };
        pointer.set_cursor(self.enter_serial, None, 0, 0);
        let lock = self.g.constraints.lock_pointer(
            &edge.surface,
            pointer,
            None,
            zwp_pointer_constraints_v1::Lifetime::Persistent,
            &self.qh,
            (),
        );
        let inhibitor = self.g.inhibit.inhibit_shortcuts(&edge.surface, &self.g.seat, &self.qh, ());
        edge.layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::Exclusive);
        edge.surface.commit();
        self.capture = Some(Capture { edge: edge.id, lock, inhibitor });
        self.held_local.clear();
    }

    fn stop_capture(&mut self) {
        let Some(c) = self.capture.take() else { return };
        c.lock.destroy();
        c.inhibitor.destroy();
        if let Some(e) = self.edges.iter().find(|e| e.id == c.edge) {
            e.layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            e.surface.commit();
        }
        self.held_local.clear();
        info!("input is back on {}", self.config.my_name());
    }

    /// Hand input back when the strip that has it goes away, like with its monitor.
    fn lost_edge(&mut self, id: u64) {
        self.edges_dirty = true;
        if self.capture.as_ref().is_some_and(|c| c.edge == id) {
            let actions = self.core.release(Instant::now());
            self.apply(actions);
        }
    }

    /// Something else here took the keyboard, like the lock screen. It gets the releases of
    /// the keys that are down now, so let go of them over there.
    fn lost_keyboard(&mut self) {
        for key in std::mem::take(&mut self.held_local) {
            self.forward(Msg::Key { key, pressed: false });
        }
        self.forward(Msg::Modifiers { depressed: 0, latched: 0, locked: 0, group: 0 });
    }

    fn forward(&self, msg: Msg) {
        if let Some(target) = self.core.controlling() {
            self.send(target, msg);
        }
    }

    // ---- injection (being controlled) ----

    pub fn begin_controlled(&mut self, keymap: Vec<u8>) {
        self.end_controlled();
        self.vptr = Some(self.g.virtual_pointer.create_virtual_pointer(Some(&self.g.seat), &self.qh, ()));
        // Its keyboard's layout may still be on its way.
        self.set_keymap(if keymap.is_empty() { self.keymap.clone() } else { keymap });
        if let Some(by) = self.core.controlled_by() {
            info!("controlled by {}", self.config.name(by));
        }
    }

    /// Type with this layout from now on.
    fn set_keymap(&mut self, keymap: Vec<u8>) {
        if keymap.is_empty() {
            return;
        }
        let (fd, size) = match keymap_fd(&keymap) {
            Ok(keymap) => keymap,
            Err(e) => {
                info!("couldn't load the keymap: {e}");
                return;
            }
        };
        let keyboard = self
            .vkbd
            .get_or_insert_with(|| self.g.virtual_keyboard.create_virtual_keyboard(&self.g.seat, &self.qh, ()));
        keyboard.keymap(wl_keyboard::KeymapFormat::XkbV1 as u32, fd.as_fd(), size);
    }

    pub fn end_controlled(&mut self) {
        let t = self.now();
        if let Some(k) = self.vkbd.take() {
            for key in self.held_keys.drain() {
                k.key(t, key, 0);
            }
            k.modifiers(0, 0, 0, 0);
            k.destroy();
        }
        if let Some(p) = self.vptr.take() {
            for b in self.held_buttons.drain() {
                p.button(t, b, wl_pointer::ButtonState::Released);
            }
            p.frame();
            p.destroy();
        }
        self.held_keys.clear();
        self.held_buttons.clear();
        self.v120 = [0; 2];
    }

    fn inject(&mut self, msg: Msg) {
        let t = self.now();
        let axis = |a: u32| wl_pointer::Axis::try_from(a).ok();
        match msg {
            Msg::Keymap { keymap } => {
                self.set_keymap(keymap);
            }
            Msg::Key { key, pressed } => {
                let Some(k) = &self.vkbd else { return };
                if pressed {
                    self.held_keys.insert(key);
                } else if !self.held_keys.remove(&key) {
                    return; // Never pressed here: don't send a stray release.
                }
                k.key(t, key, pressed as u32);
            }
            Msg::Modifiers { depressed, latched, locked, group } => {
                if let Some(k) = &self.vkbd {
                    k.modifiers(depressed, latched, locked, group);
                }
            }
            msg => {
                let Some(p) = &self.vptr else { return };
                match msg {
                    Msg::Motion { dx, dy } => {
                        p.motion(t, dx as f64, dy as f64);
                        p.frame();
                    }
                    Msg::Button { button, pressed } => {
                        if pressed {
                            self.held_buttons.insert(button);
                        } else if !self.held_buttons.remove(&button) {
                            return;
                        }
                        let state =
                            if pressed { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
                        p.button(t, button, state);
                    }
                    Msg::AxisSource { source } => {
                        if let Ok(s) = wl_pointer::AxisSource::try_from(source) {
                            p.axis_source(s);
                        }
                    }
                    Msg::AxisValue120 { axis, value120 } => {
                        if let Some(acc) = self.v120.get_mut(axis as usize) {
                            *acc += value120;
                        }
                    }
                    Msg::Axis { axis: a, value } => {
                        let Some(ax) = axis(a) else { return };
                        let acc = self.v120.get_mut(a as usize).map(|acc| {
                            let steps = *acc / 120;
                            *acc -= steps * 120;
                            steps
                        });
                        match acc {
                            Some(steps) if steps != 0 => p.axis_discrete(t, ax, value as f64, steps),
                            _ => p.axis(t, ax, value as f64),
                        }
                    }
                    Msg::AxisStop { axis: a } => {
                        if let Some(ax) = axis(a) {
                            p.axis_stop(t, ax);
                        }
                    }
                    Msg::Frame => p.frame(),
                    _ => {}
                }
            }
        }
    }

    // ---- clipboard ----

    fn push_clipboard(&mut self, to: String) {
        let Some(tag) = self.clip_tag.clone() else { return };
        if self.peer_tags.get(&to) == Some(&tag) {
            return; // They already have it.
        }
        self.peer_tags.insert(to.clone(), tag.clone());

        if let Some((source, own_tag)) = &self.own
            && *own_tag == tag
        {
            let entries = source.data::<SourceData>().unwrap().entries.clone();
            self.send_clipboard(&to, tag, entries);
            return;
        }

        let Some(offer) = &self.selection else { return };
        let mimes = offer.data::<OfferMimes>().unwrap().0.lock().unwrap().clone();
        let mut pipes = vec![];
        for (offered, send_as) in clip::pick(&mimes) {
            let Ok((read, write)) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC) else { continue };
            offer.receive(offered, write.as_fd());
            pipes.push((send_as, read));
        }
        if pipes.is_empty() {
            return;
        }
        let _ = self.conn.flush();
        let events = self.events.clone();
        thread::spawn(move || {
            let mut entries = vec![];
            let mut total = 0;
            let deadline = Instant::now() + clip::READ_TIMEOUT;
            for (mime, read) in pipes {
                match clip::read_pipe(read, clip::MAX_BYTES - total, deadline) {
                    Ok(data) if !data.is_empty() => {
                        total += data.len();
                        entries.push((mime, data));
                    }
                    Ok(_) => {}
                    Err(e) => info!("couldn't read {mime} from the clipboard: {e}"),
                }
            }
            if !entries.is_empty() {
                events.send(Event::ClipboardRead { to, tag, entries: Arc::new(entries) });
            }
        });
    }

    fn send_clipboard(&self, to: &str, tag: Tag, entries: Entries) {
        let Some(net) = &self.net else { return };
        let size = entries.iter().map(|(_, d)| d.len()).sum();
        debug!("sending clipboard ({size} bytes) to {}", self.config.name(to));
        net.send_clipboard(to, Msg::Clipboard { origin: tag.origin, seq: tag.seq, entries }, size);
    }

    fn receive_clipboard(&mut self, from: &str, tag: Tag, entries: Entries) {
        // A big one takes a while, and something newer from the same machine can overtake it.
        if self.clip_tag.as_ref().is_some_and(|t| t.origin == tag.origin && t.seq > tag.seq) {
            return;
        }
        self.peer_tags.insert(from.to_string(), tag.clone());
        if self.clip_tag.as_ref() == Some(&tag) || !clip::accept(&entries) {
            return;
        }
        let (Some(dc), Some(device)) = (&self.g.data_control, &self.device) else { return };
        let offers = clip::offers(&entries);
        let source = dc.create_data_source(&self.qh, SourceData { entries });
        for mime in offers {
            source.offer(mime);
        }
        device.set_selection(Some(&source));
        if let Some((old, _)) = self.own.replace((source, tag.clone())) {
            old.destroy();
        }
        debug!("clipboard from {} (copied on {})", self.config.name(from), self.config.name(&tag.origin));
        self.clip_tag = Some(tag);
    }

    fn on_selection(&mut self, offer: Option<ZwlrDataControlOfferV1>) {
        if let Some(old) = self.selection.take() {
            old.destroy();
        }
        let Some(offer) = offer else { return };
        let ours = offer.data::<OfferMimes>().is_some_and(|m| m.0.lock().unwrap().iter().any(|m| m == clip::MARKER));
        if !ours {
            self.clip_seq += 1;
            self.clip_tag = Some(Tag { origin: self.me().to_string(), seq: self.clip_seq });
            debug!("copied locally");
        }
        self.selection = Some(offer);
    }
}

fn transparent_buffer(shm: &WlShm, qh: &QueueHandle<App>, width: u32, height: u32) -> Option<WlBuffer> {
    let stride = width * 4;
    let size = stride * height;
    let fd = rustix::fs::memfd_create("reach-edge", MemfdFlags::CLOEXEC).ok()?;
    let file = File::from(fd);
    file.set_len(size as u64).ok()?; // Zeroed: fully transparent ARGB.
    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let buffer =
        pool.create_buffer(0, width as i32, height as i32, stride as i32, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    Some(buffer)
}

fn keymap_fd(keymap: &[u8]) -> io::Result<(File, u32)> {
    let fd = rustix::fs::memfd_create("reach-keymap", MemfdFlags::CLOEXEC)?;
    let mut file = File::from(fd);
    file.write_all(keymap)?;
    file.write_all(&[0])?;
    Ok((file, keymap.len() as u32 + 1))
}

/// Read with pread: the compositor shares one keymap file (and so one file
/// offset) between all its clients, so a plain read would move it for everyone.
fn read_keymap(fd: std::os::fd::OwnedFd, size: u32) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let file = File::from(fd);
    let mut data = vec![0u8; size as usize];
    let mut filled = 0;
    while filled < data.len() {
        match file.read_at(&mut data[filled..], filled as u64)? {
            0 => break,
            n => filled += n,
        }
    }
    data.truncate(filled);
    while data.last() == Some(&0) {
        data.pop();
    }
    Ok(data)
}

// ---- Wayland event handlers ----

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == WlOutput::interface().name => {
                let wl = registry.bind(name, version.min(4), qh, name);
                state.outputs.push(Output { global: name, wl, name: None });
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = state.outputs.iter().position(|o| o.global == name) {
                    let o = state.outputs.remove(i);
                    if o.wl.version() >= 3 {
                        o.wl.release();
                    }
                    state.edges_dirty = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for App {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, global: &u32, _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_output::Event::Name { name } => {
                if let Some(o) = state.outputs.iter_mut().find(|o| o.global == *global) {
                    o.name = Some(name);
                }
            }
            wl_output::Event::Done => state.edges_dirty = true,
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event else { return };
        if caps.contains(wl_seat::Capability::Pointer) {
            if state.pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                state.relative_pointer = Some(state.g.relative.get_relative_pointer(&pointer, qh, ()));
                state.pointer = Some(pointer);
            }
        } else if state.pointer.is_some() || state.relative_pointer.is_some() {
            if state.core.controlling().is_some() {
                let actions = state.core.release(Instant::now());
                state.apply(actions);
            } else if state.capture.is_some() {
                state.stop_capture();
            }
            state.edge_hit = None;
            if let Some(rp) = state.relative_pointer.take() {
                rp.destroy();
            }
            if let Some(p) = state.pointer.take() {
                p.release();
            }
        }
        if caps.contains(wl_seat::Capability::Keyboard) {
            if state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else if let Some(k) = state.keyboard.take() {
            if state.core.controlling().is_some() {
                state.lost_keyboard();
            } else {
                state.held_local.clear();
            }
            k.release();
        }
    }
}

impl Dispatch<WlPointer, ()> for App {
    fn event(state: &mut Self, _: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::Event as E;
        let raw = |w: WEnum<wl_pointer::Axis>| match w {
            WEnum::Value(a) => a as u32,
            WEnum::Unknown(u) => u,
        };
        match event {
            E::Enter { serial, surface, surface_y, .. } => state.on_edge(&surface, serial, surface_y),
            _ if state.core.controlling().is_none() => {}
            E::Button { button, state: s, .. } => {
                state.forward(Msg::Button { button, pressed: s == WEnum::Value(wl_pointer::ButtonState::Pressed) })
            }
            E::Axis { axis, value, .. } => state.forward(Msg::Axis { axis: raw(axis), value: value as f32 }),
            E::AxisSource { axis_source } => {
                let source = match axis_source {
                    WEnum::Value(s) => s as u32,
                    WEnum::Unknown(u) => u,
                };
                state.forward(Msg::AxisSource { source })
            }
            E::AxisStop { axis, .. } => state.forward(Msg::AxisStop { axis: raw(axis) }),
            E::AxisDiscrete { axis, discrete } => {
                state.forward(Msg::AxisValue120 { axis: raw(axis), value120: discrete * 120 })
            }
            E::AxisValue120 { axis, value120 } => state.forward(Msg::AxisValue120 { axis: raw(axis), value120 }),
            E::Frame => state.forward(Msg::Frame),
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion { dx, dy, .. } = event
            && state.capture.is_some()
        {
            state.forward(Msg::Motion { dx: dx as f32, dy: dy as f32 });
        }
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(state: &mut Self, _: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
                match read_keymap(fd, size) {
                    // Each keyboard has its own layout, and dictation types with one it makes up.
                    Ok(k) if k != state.keymap => {
                        state.keymap = k.clone();
                        if state.core.controlling().is_some() {
                            state.forward(Msg::Keymap { keymap: k });
                        }
                    }
                    Ok(_) => {}
                    Err(e) => info!("couldn't read the keymap: {e}"),
                }
            }
            wl_keyboard::Event::Key { key, state: s, .. } if state.core.controlling().is_some() => {
                let pressed = match s {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => true,
                    WEnum::Value(wl_keyboard::KeyState::Released) => false,
                    _ => return, // Repeats are the receiving side's business.
                };
                if pressed {
                    state.held_local.insert(key);
                } else {
                    state.held_local.remove(&key);
                }
                state.forward(Msg::Key { key, pressed });
                if pressed && RELEASE_KEYS.iter().all(|k| state.held_local.contains(k)) {
                    let actions = state.core.release(Instant::now());
                    state.apply(actions);
                }
            }
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. }
                if state.core.controlling().is_some() =>
            {
                state.forward(Msg::Modifiers {
                    depressed: mods_depressed,
                    latched: mods_latched,
                    locked: mods_locked,
                    group,
                });
            }
            wl_keyboard::Event::Leave { .. } if state.core.controlling().is_some() => state.lost_keyboard(),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u64> for App {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                state.configure_edge(*id, width, height);
            }
            zwlr_layer_surface_v1::Event::Closed => state.lost_edge(*id),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id } => state.on_selection(id),
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            zwlr_data_control_device_v1::Event::Finished => {
                info!("clipboard access ended by the compositor");
                state.device = None;
            }
            _ => {}
        }
    }

    event_created_child!(App, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, OfferMimes::default()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, OfferMimes> for App {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        mimes: &OfferMimes,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            mimes.0.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, SourceData> for App {
    fn event(
        state: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        data: &SourceData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                clip::write_pipe(fd, data.entries.clone(), mime_type);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                if state.own.as_ref().is_some_and(|(s, _)| s == source) {
                    state.own = None;
                }
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, (Side, f32)> for App {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        &(side, y): &(Side, f32),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Err(e) = state.hypr.warp(side, y)
        {
            info!("couldn't move the cursor: {e}");
        }
    }
}

delegate_noop!(App: WlCompositor);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: WlShmPool);
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ZwlrLayerShellV1);
delegate_noop!(App: ZwpPointerConstraintsV1);
delegate_noop!(App: ignore ZwpLockedPointerV1);
delegate_noop!(App: ZwpRelativePointerManagerV1);
delegate_noop!(App: ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(App: ignore ZwpKeyboardShortcutsInhibitorV1);
delegate_noop!(App: ZwlrVirtualPointerManagerV1);
delegate_noop!(App: ZwlrVirtualPointerV1);
delegate_noop!(App: ZwpVirtualKeyboardManagerV1);
delegate_noop!(App: ZwpVirtualKeyboardV1);
delegate_noop!(App: ZwlrDataControlManagerV1);

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use super::*;
    use crate::core::Layout;

    fn wl_msg(object_id: u32, opcode: u16, args: &[u32]) -> Vec<u8> {
        let size = (8 + args.len() * 4) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&object_id.to_ne_bytes());
        out.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
        for w in args {
            out.extend_from_slice(&w.to_ne_bytes());
        }
        out
    }

    fn wl_global_event(registry_id: u32, name: u32, iface: &str, version: u32) -> Vec<u8> {
        let bytes = iface.as_bytes();
        let len_with_nul = (bytes.len() + 1) as u32;
        let padded = (bytes.len() + 1).div_ceil(4) * 4;
        let size = (8 + 4 + 4 + padded + 4) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&registry_id.to_ne_bytes());
        out.extend_from_slice(&(size << 16).to_ne_bytes()); // wl_registry::global opcode = 0
        out.extend_from_slice(&name.to_ne_bytes());
        out.extend_from_slice(&len_with_nul.to_ne_bytes());
        out.extend_from_slice(bytes);
        out.resize(out.len() + padded - bytes.len(), 0);
        out.extend_from_slice(&version.to_ne_bytes());
        out
    }

    fn read_wire_msg(sock: &mut UnixStream) -> Option<(u32, u16, Vec<u32>)> {
        let mut hdr = [0u8; 8];
        match sock.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => return None,
            Err(e) => panic!("mock Wayland read failed: {e}"),
        }
        let obj = u32::from_ne_bytes(hdr[0..4].try_into().unwrap());
        let word = u32::from_ne_bytes(hdr[4..8].try_into().unwrap());
        let size = (word >> 16) as usize;
        let opcode = (word & 0xffff) as u16;
        let mut body = vec![0u8; size - 8];
        sock.read_exact(&mut body).unwrap();
        let args = body.as_chunks::<4>().0.iter().map(|&c| u32::from_ne_bytes(c)).collect();
        Some((obj, opcode, args))
    }

    fn decode_wl_bind_new_id(args: &[u32]) -> (u32, u32) {
        // wl_registry::bind(name: u32, iface: string, version: u32, new_id: u32)
        let name = args[0];
        let str_len = args[1] as usize;
        let str_words = str_len.div_ceil(4);
        let new_id = args[2 + str_words + 1];
        (name, new_id)
    }

    fn drain_requests(sock: &mut UnixStream) -> Vec<(u32, u16, Vec<u32>)> {
        sock.set_nonblocking(true).unwrap();
        let mut msgs = vec![];
        while let Some(m) = read_wire_msg(sock) {
            msgs.push(m);
        }
        sock.set_nonblocking(false).unwrap();
        msgs
    }

    fn setup_mock_app() -> (App, EventQueue<App>, UnixStream, u32, u32, u32, u32) {
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        server_sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let conn = Connection::from_socket(client_sock).unwrap();

        let globals_spec: &[(u32, &str, u32)] = &[
            (1, "wl_compositor", 6),
            (2, "wl_shm", 1),
            (3, "wl_seat", 8),
            (4, "zwlr_layer_shell_v1", 4),
            (5, "zwp_pointer_constraints_v1", 1),
            (6, "zwp_relative_pointer_manager_v1", 1),
            (7, "zwp_keyboard_shortcuts_inhibit_manager_v1", 1),
            (8, "zwlr_virtual_pointer_manager_v1", 2),
            (9, "zwp_virtual_keyboard_manager_v1", 1),
        ];

        let (globals, queue) = thread::scope(|s| {
            let srv = s.spawn(|| {
                let mut reg_id = 0u32;
                loop {
                    let (obj, op, args) = read_wire_msg(&mut server_sock).unwrap();
                    if obj == 1 && op == 1 {
                        // wl_display::get_registry
                        reg_id = args[0];
                        for &(name, iface, ver) in globals_spec {
                            server_sock.write_all(&wl_global_event(reg_id, name, iface, ver)).unwrap();
                        }
                    } else if obj == 1 && op == 0 {
                        // wl_display::sync
                        let cb_id = args[0];
                        server_sock.write_all(&wl_msg(cb_id, 0, &[0])).unwrap();
                        server_sock.write_all(&wl_msg(1, 1, &[cb_id])).unwrap();
                        break;
                    }
                }
                reg_id
            });
            let init = registry_queue_init::<App>(&conn).unwrap();
            let _reg_id = srv.join().unwrap();
            init
        });

        let qh = queue.handle();
        let g = bind_globals(&globals, &qh).unwrap();
        conn.flush().unwrap();

        let mut seat_id = 0u32;
        let mut rel_mgr_id = 0u32;
        let mut constraints_id = 0u32;
        let mut inhibit_id = 0u32;
        for (_, op, args) in drain_requests(&mut server_sock) {
            if op == 0 && args.len() >= 4 {
                let (name, new_id) = decode_wl_bind_new_id(&args);
                match name {
                    3 => seat_id = new_id,
                    5 => constraints_id = new_id,
                    6 => rel_mgr_id = new_id,
                    7 => inhibit_id = new_id,
                    _ => {}
                }
            }
        }
        assert_ne!(seat_id, 0);
        assert_ne!(rel_mgr_id, 0);
        assert_ne!(constraints_id, 0);
        assert_ne!(inhibit_id, 0);

        let (events, _rx) = events::channel().unwrap();
        let config = Config::new(Arrangement::default(), None);
        let layout = Layout { screens: vec!["me".into(), "peer".into()], me: "me".into() };
        let app = App {
            conn,
            qh,
            config,
            core: Core::new(layout, 1),
            net: None,
            events,
            hypr: Hypr::dummy(),
            started: Instant::now(),
            outputs: vec![],
            pointer: None,
            relative_pointer: None,
            keyboard: None,
            keymap: vec![],
            edges: vec![],
            edges_dirty: false,
            next_edge_id: 0,
            edge_hit: None,
            enter_serial: 0,
            capture: None,
            held_local: HashSet::new(),
            vptr: None,
            vkbd: None,
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            v120: [0; 2],
            device: None,
            selection: None,
            clip_tag: None,
            clip_seq: 0,
            own: None,
            peer_tags: HashMap::new(),
            circle: Default::default(),
            nearby: None,
            status_written: String::new(),
            status_dirty: false,
            g,
        };
        (app, queue, server_sock, seat_id, rel_mgr_id, constraints_id, inhibit_id)
    }

    fn deliver_capabilities(app: &mut App, queue: &mut EventQueue<App>, server_sock: &mut UnixStream, seat_id: u32, caps: u32) {
        // wl_seat::capabilities event opcode = 0
        server_sock.write_all(&wl_msg(seat_id, 0, &[caps])).unwrap();
        if let Some(guard) = app.conn.prepare_read() {
            guard.read().unwrap();
        }
        queue.dispatch_pending(app).unwrap();
        app.conn.flush().unwrap();
    }

    #[test]
    fn seat_capability_loss_releases_devices_and_rebinds_on_replug() {
        let (mut app, mut queue, mut srv, seat_id, rel_mgr_id, constraints_id, inhibit_id) = setup_mock_app();
        let ptr_bit = wl_seat::Capability::Pointer.bits();
        let kbd_bit = wl_seat::Capability::Keyboard.bits();

        // 1. Initial capabilities advertise both pointer and keyboard.
        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, ptr_bit | kbd_bit);
        assert!(app.pointer.is_some());
        assert!(app.relative_pointer.is_some());
        assert!(app.keyboard.is_some());

        let reqs = drain_requests(&mut srv);
        let ptr1 = reqs.iter().find(|(o, op, _)| *o == seat_id && *op == 0).unwrap().2[0];
        let rptr1 = reqs.iter().find(|(o, op, _)| *o == rel_mgr_id && *op == 1).unwrap().2[0];
        let kbd1 = reqs.iter().find(|(o, op, _)| *o == seat_id && *op == 1).unwrap().2[0];

        // 2. Start controlling a peer so capture is active with a locked pointer and held key.
        app.core.peer_up("peer");
        let surface = app.g.compositor.create_surface(&app.qh, ());
        let layer = app.g.layer_shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "reach".into(),
            &app.qh,
            1,
        );
        app.edges.push(Edge { id: 1, side: Side::Right, output: None, surface: surface.clone(), layer, buffer: None, size: (1, 100) });
        app.on_edge(&surface, 99, 50.0);
        app.held_local.insert(30);
        app.conn.flush().unwrap();
        assert_eq!(app.core.controlling(), Some("peer"));
        assert!(app.capture.is_some());

        let cap_reqs = drain_requests(&mut srv);
        let lock_id = cap_reqs.iter().find(|(o, op, _)| *o == constraints_id && *op == 1).unwrap().2[0];
        let inh_id = cap_reqs.iter().find(|(o, op, _)| *o == inhibit_id && *op == 1).unwrap().2[0];

        // 3. Pointer capability disappears while controlling: release control & capture before pointer teardown.
        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, kbd_bit);
        assert!(app.core.controlling().is_none());
        assert!(app.capture.is_none());
        assert!(app.pointer.is_none());
        assert!(app.relative_pointer.is_none());
        assert!(app.edge_hit.is_none());
        assert!(app.held_local.is_empty());
        assert!(app.keyboard.is_some());

        let drop_reqs = drain_requests(&mut srv);
        let pos_lock = drop_reqs.iter().position(|(o, op, _)| *o == lock_id && *op == 0).unwrap();
        let pos_inh = drop_reqs.iter().position(|(o, op, _)| *o == inh_id && *op == 0).unwrap();
        let pos_rptr = drop_reqs.iter().position(|(o, op, _)| *o == rptr1 && *op == 0).unwrap();
        let pos_ptr = drop_reqs.iter().position(|(o, op, _)| *o == ptr1 && *op == 1).unwrap();
        assert!(pos_lock < pos_ptr && pos_inh < pos_ptr);
        assert!(pos_rptr < pos_ptr);
        assert!(!drop_reqs.iter().any(|(o, _, _)| *o == kbd1));

        // 4. Pointer capability returns: fresh wl_pointer and relative_pointer are bound, keyboard untouched.
        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, ptr_bit | kbd_bit);
        assert!(app.pointer.is_some());
        assert!(app.relative_pointer.is_some());
        assert!(app.keyboard.is_some());

        let rebind_reqs = drain_requests(&mut srv);
        let ptr2 = rebind_reqs.iter().find(|(o, op, _)| *o == seat_id && *op == 0).unwrap().2[0];
        let rptr2 = rebind_reqs.iter().find(|(o, op, _)| *o == rel_mgr_id && *op == 1).unwrap().2[0];
        assert_ne!(ptr2, ptr1);
        assert_ne!(rptr2, rptr1);
        assert!(!rebind_reqs.iter().any(|(o, op, _)| *o == seat_id && *op == 1));

        // 5. Keyboard capability disappears while controlling: held keys clear and wl_keyboard is released.
        app.core = Core::new(Layout { screens: vec!["me".into(), "peer".into()], me: "me".into() }, 2);
        app.core.peer_up("peer");
        app.on_edge(&surface, 100, 50.0);
        app.held_local.insert(42);
        app.conn.flush().unwrap();
        let _ = drain_requests(&mut srv);
        assert_eq!(app.core.controlling(), Some("peer"));

        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, ptr_bit);
        assert!(app.keyboard.is_none());
        assert!(app.held_local.is_empty());
        assert_eq!(app.core.controlling(), Some("peer"));
        assert!(app.pointer.is_some());

        let kbd_drop = drain_requests(&mut srv);
        assert!(kbd_drop.iter().any(|(o, op, _)| *o == kbd1 && *op == 0));

        // 6. Keyboard capability returns: fresh wl_keyboard is bound without touching pointer.
        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, ptr_bit | kbd_bit);
        assert!(app.keyboard.is_some());
        let kbd_rebind = drain_requests(&mut srv);
        let kbd2 = kbd_rebind.iter().find(|(o, op, _)| *o == seat_id && *op == 1).unwrap().2[0];
        assert_ne!(kbd2, kbd1);
        assert!(!kbd_rebind.iter().any(|(o, op, _)| *o == seat_id && *op == 0));

        // 7. Simultaneous pointer and keyboard loss (e.g. dock/KVM unplug) while controlling.
        app.held_local.insert(42);
        deliver_capabilities(&mut app, &mut queue, &mut srv, seat_id, 0);
        assert!(app.core.controlling().is_none());
        assert!(app.capture.is_none());
        assert!(app.pointer.is_none());
        assert!(app.relative_pointer.is_none());
        assert!(app.keyboard.is_none());
        assert!(app.held_local.is_empty());

        let all_drop = drain_requests(&mut srv);
        assert!(all_drop.iter().any(|(o, op, _)| *o == rptr2 && *op == 0));
        assert!(all_drop.iter().any(|(o, op, _)| *o == ptr2 && *op == 1));
        assert!(all_drop.iter().any(|(o, op, _)| *o == kbd2 && *op == 0));
    }
}
