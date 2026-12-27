//! One connection per pair of machines, carried by Circle (see `ring`), which
//! encrypts it and has already shown that both ends belong to the same person.
//!
//! Each machine dials the others in its arrangement, and accepts any machine in
//! its Circle. That lets a machine without an arrangement yet be handed one.
//!
//! If a pair ends up with two connections, both keep the one dialed by the
//! machine whose key sorts first, so they agree without talking about it.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufReader, BufWriter, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::events::{Event, EventTx};
use crate::proto::{Msg, VERSION, read_hello, read_msg, write_msg};
use crate::ring::{Carrier, Tunnel};
use crate::{debug, info};

const PING_EVERY: Duration = Duration::from_secs(5);
const DEAD_AFTER: Duration = Duration::from_secs(20);
/// While one machine controls the other, since a key held when the connection dies
/// stays down until that's noticed.
const PING_CONTROLLED_EVERY: Duration = Duration::from_secs(1);
const CONTROLLED_DEAD_AFTER: Duration = Duration::from_secs(5);
/// A machine this many messages behind isn't reading any more: seconds of mouse movement.
const MAX_QUEUED: usize = 10_000;
/// How long a clipboard may go without getting any further.
const CLIPBOARD_STALLED: Duration = Duration::from_secs(20);
const DIAL_CHECK_EVERY: Duration = Duration::from_secs(2);
const HELLO_TIMEOUT: Duration = Duration::from_secs(3);
/// Logging in to the other machine takes a few round trips before Reach answers.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const HEAD_START: Duration = Duration::from_secs(6);

struct Link {
    generation: u64,
    tx: SyncSender<Msg>,
    /// Dialed by the machine whose key sorts first.
    canonical: bool,
    stream: UnixStream,
}

struct Inner {
    config: Mutex<Config>,
    events: EventTx,
    carrier: Box<dyn Carrier>,
    links: Mutex<HashMap<String, Link>>,
    dialing: Mutex<HashSet<String>>,
    /// When each machine was last dialed, and why that failed.
    dialed: Mutex<HashMap<String, Instant>>,
    dial_errors: Mutex<HashMap<String, String>>,
    unconnected_since: Mutex<HashMap<String, Instant>>,
    /// Has the dial loop look right away.
    wake: Sender<()>,
    generation: AtomicU64,
}

#[derive(Clone)]
pub struct Net {
    inner: Arc<Inner>,
}

impl Net {
    pub fn start(config: Config, events: EventTx, carrier: impl Carrier + 'static) -> io::Result<Net> {
        let listener = carrier.listen()?;
        let (wake, woken) = mpsc::channel();
        let inner = Arc::new(Inner {
            config: Mutex::new(config),
            events,
            carrier: Box::new(carrier),
            links: Mutex::default(),
            dialing: Mutex::default(),
            dialed: Mutex::default(),
            dial_errors: Mutex::default(),
            unconnected_since: Mutex::default(),
            wake,
            generation: AtomicU64::new(0),
        });
        let accepting = inner.clone();
        thread::spawn(move || accept_loop(accepting, listener));
        let dialing = inner.clone();
        thread::spawn(move || dial_loop(dialing, woken));
        Ok(Net { inner })
    }

    /// Switch to a new config: a new arrangement, or a change to the Circle. Machines
    /// that are out of the Circle are cut off, since their connection would live on.
    ///
    /// `here` means it was changed on this machine. The machines that are new in the row
    /// don't know that yet, so this one connects without giving them a head start.
    pub fn set_config(&self, config: Config, here: bool) {
        for (key, link) in self.inner.links.lock().unwrap().iter() {
            if !config.in_circle(key) {
                info!("{} is out of the Circle", config.name(key));
                let _ = link.stream.shutdown(Shutdown::Both);
            }
        }
        let old = std::mem::replace(&mut *self.inner.config.lock().unwrap(), config.clone());
        if here && let Some(waited) = Instant::now().checked_sub(HEAD_START) {
            let new = config.peers().filter(|p| !old.peers().any(|o| o == *p));
            self.inner.unconnected_since.lock().unwrap().extend(new.map(|p| (p.to_string(), waited)));
        }
        let _ = self.inner.wake.send(());
    }

    /// Queue `msg` for `to`. Returns false if that machine isn't connected, or stopped reading,
    /// which ends the connection.
    pub fn send(&self, to: &str, msg: Msg) -> bool {
        let links = self.inner.links.lock().unwrap();
        let Some(link) = links.get(to) else { return false };
        let queued = link.tx.try_send(msg).is_ok();
        if !queued {
            let _ = link.stream.shutdown(Shutdown::Both);
        }
        queued
    }

    /// Send a clipboard. A big one goes over a connection of its own, because everything
    /// on this one waits its turn, and input can't.
    pub fn send_clipboard(&self, to: &str, clipboard: Msg, size: usize) {
        if size <= crate::clip::SMALL {
            self.send(to, clipboard);
            return;
        }
        let (inner, to) = (self.inner.clone(), to.to_string());
        thread::spawn(move || {
            let sent = dial(&inner, &to, true).and_then(|mut stream| {
                stream.set_write_timeout(Some(CLIPBOARD_STALLED))?;
                write_msg(&mut stream, &clipboard)?;
                stream.shutdown(Shutdown::Write)
            });
            if let Err(e) = sent {
                info!("couldn't send the clipboard to {}: {e}", inner.name(&to));
            }
        });
    }

    /// The machines connected right now, in or out of the arrangement.
    pub fn connected(&self) -> Vec<String> {
        self.inner.links.lock().unwrap().keys().cloned().collect()
    }
}

impl Inner {
    fn name(&self, key: &str) -> String {
        self.config.lock().unwrap().name(key)
    }

    /// Whether `key` is in the Circle right now, by its own file.
    fn in_circle(&self, key: &str) -> bool {
        self.carrier.ring().is_some_and(|r| r.find(key).is_some())
    }
}

/// Every couple of seconds, dial each machine in the arrangement that isn't
/// connected. The machine whose key sorts first dials right away; the other
/// gives it a head start, and only dials when it doesn't (because it has no
/// arrangement yet, say), so a pair rarely ends up with two connections.
fn dial_loop(inner: Arc<Inner>, woken: Receiver<()>) {
    loop {
        let (me, peers) = {
            let config = inner.config.lock().unwrap();
            let mut peers: Vec<String> = config.peers().map(str::to_string).collect();
            if peers.is_empty()
                && inner.carrier.dial_unarranged()
                && let Some(ring) = inner.carrier.ring()
            {
                peers = ring.machines.into_iter().map(|m| m.key).collect();
            }
            (config.layout.me.clone(), peers)
        };
        let now = Instant::now();
        let connected: HashSet<String> = inner.links.lock().unwrap().keys().cloned().collect();
        let mut unconnected_since = inner.unconnected_since.lock().unwrap();
        unconnected_since.retain(|p, _| peers.contains(p) && !connected.contains(p));
        for peer in peers {
            if connected.contains(&peer) {
                continue;
            }
            let since = *unconnected_since.entry(peer.clone()).or_insert(now);
            if me > peer && now.duration_since(since) < inner.carrier.head_start() {
                continue;
            }
            let retry_every = inner.carrier.retry_every();
            if inner.dialed.lock().unwrap().get(&peer).is_some_and(|at| at.elapsed() < retry_every) {
                continue;
            }
            if !inner.dialing.lock().unwrap().insert(peer.clone()) {
                continue;
            }
            inner.dialed.lock().unwrap().insert(peer.clone(), now);
            let inner = inner.clone();
            thread::spawn(move || {
                let dialed = dial(&inner, &peer, false);
                inner.dialing.lock().unwrap().remove(&peer);
                match dialed {
                    Ok(stream) => {
                        inner.dial_errors.lock().unwrap().remove(&peer);
                        run_session(&inner, &peer, stream, true);
                    }
                    Err(e) => {
                        let e = e.to_string();
                        if inner.dial_errors.lock().unwrap().insert(peer.clone(), e.clone()).as_ref() != Some(&e) {
                            info!("can't reach {}: {e} (will keep trying)", inner.name(&peer));
                        }
                    }
                }
            });
        }
        drop(unconnected_since);
        let _ = woken.recv_timeout(DIAL_CHECK_EVERY);
    }
}

fn dial(inner: &Inner, peer: &str, clipboard: bool) -> io::Result<UnixStream> {
    let me = inner.config.lock().unwrap().layout.me.clone();
    let machine = inner.carrier.ring().and_then(|r| r.find(peer).cloned());
    let machine = machine.ok_or_else(|| io::Error::other("it isn't in this machine's Circle"))?;
    let mut tunnel: Tunnel = inner.carrier.connect(&machine.name)?;
    let hello = tunnel
        .stream
        .set_read_timeout(Some(DIAL_TIMEOUT))
        .and_then(|_| write_msg(&mut tunnel.stream, &Msg::Hello { version: VERSION, key: me, clipboard }))
        .and_then(|_| read_hello(&mut tunnel.stream));
    match hello {
        Ok(Msg::Hello { version: VERSION, key, .. }) if key == peer => Ok(tunnel.keep()),
        Ok(Msg::Hello { version: VERSION, .. }) => Err(tunnel.fail(io::Error::other("another machine answered"))),
        Ok(Msg::Hello { version, .. }) => {
            Err(tunnel.fail(io::Error::other(format!("it speaks protocol v{version}, this machine v{VERSION}"))))
        }
        Ok(_) => Err(tunnel.fail(io::Error::other("unexpected handshake"))),
        Err(e) => Err(tunnel.fail(e)),
    }
}

fn accept_loop(inner: Arc<Inner>, listener: UnixListener) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        let inner = inner.clone();
        thread::spawn(move || match accept(&inner, stream) {
            Ok((peer, stream, false)) => run_session(&inner, &peer, stream, false),
            Ok((peer, stream, true)) => receive_clipboard(&inner, &peer, stream),
            // `reach check` connects and hangs up without a word; that's not worth a log line.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => debug!("a machine hung up before saying hello"),
            Err(e) => info!("refused a connection: {e}"),
        });
    }
}

/// Circle has already shown that the caller may act as this user, so it only has
/// to say which of the machines it is, and whether it only brings a clipboard.
fn accept(inner: &Inner, mut stream: UnixStream) -> io::Result<(String, UnixStream, bool)> {
    stream.set_read_timeout(Some(HELLO_TIMEOUT))?;
    let Msg::Hello { version, key, clipboard } = read_hello(&mut stream)? else {
        return Err(io::Error::other("unexpected handshake"));
    };
    let Some(machine) = inner.carrier.ring().and_then(|r| r.find(&key).cloned()) else {
        return Err(io::Error::other("the caller isn't in this machine's Circle"));
    };
    if version != VERSION {
        return Err(io::Error::other(format!("{} speaks protocol v{version}, this machine v{VERSION}", machine.name)));
    }
    let me = inner.config.lock().unwrap().layout.me.clone();
    write_msg(&mut stream, &Msg::Hello { version: VERSION, key: me, clipboard })?;
    Ok((key, stream, clipboard))
}

fn receive_clipboard(inner: &Inner, peer: &str, stream: UnixStream) {
    let _ = stream.set_read_timeout(Some(CLIPBOARD_STALLED));
    match read_msg(&mut BufReader::new(&stream)) {
        // It can have been taken out of the Circle while this was on its way.
        Ok(msg @ Msg::Clipboard { .. }) if inner.in_circle(peer) => inner.events.send(Event::Net(peer.to_string(), msg)),
        Ok(_) => debug!("ignored something from {} that wasn't a clipboard", inner.name(peer)),
        Err(e) => info!("lost a clipboard from {}: {e}", inner.name(peer)),
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn run_session(inner: &Inner, peer: &str, stream: UnixStream, dialed: bool) {
    let _ = stream.set_read_timeout(Some(DEAD_AFTER));
    let (Ok(write_half), Ok(handle)) = (stream.try_clone(), stream.try_clone()) else { return };

    let canonical = (inner.config.lock().unwrap().layout.me.as_str() < peer) == dialed;
    let (tx, rx) = mpsc::sync_channel::<Msg>(MAX_QUEUED);
    let generation = inner.generation.fetch_add(1, Ordering::Relaxed);
    {
        let mut links = inner.links.lock().unwrap();
        // It can have been taken out of the Circle while it was connecting. Whoever is
        // taken out after this is among the links, for `set_config` to cut off.
        if !inner.in_circle(peer) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        let replacing = match links.get(peer) {
            Some(old) if old.canonical && !canonical => {
                debug!("dropping a second connection with {}", inner.name(peer));
                let _ = stream.shutdown(Shutdown::Both);
                return;
            }
            Some(old) => {
                let _ = old.stream.shutdown(Shutdown::Both);
                true
            }
            None => false,
        };
        links.insert(peer.to_string(), Link { generation, tx, canonical, stream: handle });
        if replacing {
            // Whatever was queued on the old connection is gone, a key release or
            // a `Leave` maybe, so treat it as a drop and a reconnect: that hands
            // input back and lets go of anything held, on both sides.
            debug!("replaced the connection with {}", inner.name(peer));
            inner.events.send(Event::PeerDown(peer.to_string()));
        } else {
            info!("connected to {}", inner.name(peer));
        }
        inner.events.send(Event::PeerUp(peer.to_string()));
    }

    thread::spawn(move || {
        let mut w = BufWriter::new(&write_half);
        let mut ping_every = PING_EVERY;
        loop {
            let msg = match rx.recv_timeout(ping_every) {
                Ok(msg) => msg,
                Err(RecvTimeoutError::Timeout) => Msg::Ping,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            // Batch whatever else is already queued into the same write.
            let mut write = |msg: Msg| {
                match msg {
                    Msg::Enter { .. } => ping_every = PING_CONTROLLED_EVERY,
                    Msg::Leave { .. } => ping_every = PING_EVERY,
                    _ => {}
                }
                write_msg(&mut w, &msg)
            };
            let mut result = write(msg);
            while result.is_ok()
                && let Ok(more) = rx.try_recv()
            {
                result = write(more);
            }
            if result.and_then(|_| w.flush()).is_err() {
                break;
            }
        }
        let _ = write_half.shutdown(Shutdown::Both);
    });

    let mut reader = BufReader::new(&stream);
    let reason = loop {
        match read_msg(&mut reader) {
            Ok(Msg::Ping) => {}
            Ok(msg) => {
                match msg {
                    Msg::Enter { .. } => drop(stream.set_read_timeout(Some(CONTROLLED_DEAD_AFTER))),
                    Msg::Leave { .. } => drop(stream.set_read_timeout(Some(DEAD_AFTER))),
                    _ => {}
                }
                // Not once another connection took over, which starts with a clean slate.
                let links = inner.links.lock().unwrap();
                if links.get(peer).is_some_and(|l| l.generation == generation) {
                    inner.events.send(Event::Net(peer.to_string(), msg));
                }
            }
            Err(e) => break e,
        }
    };
    let _ = stream.shutdown(Shutdown::Both);

    let mut links = inner.links.lock().unwrap();
    if links.get(peer).is_some_and(|l| l.generation == generation) {
        links.remove(peer);
        info!("lost {}: {reason}", inner.name(peer));
        inner.events.send(Event::PeerDown(peer.to_string()));
    } else {
        debug!("replaced connection to {} closed: {reason}", inner.name(peer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Arrangement;
    use crate::events;
    use crate::ring::{self, Ring};
    use std::path::PathBuf;

    /// Machines on one computer, connected straight to each other's sockets.
    struct Wire {
        dir: PathBuf,
        me: &'static str,
        others: &'static [&'static str],
    }

    impl Carrier for Wire {
        fn ring(&self) -> Option<Ring> {
            ring(self.me, self.others)
        }
        fn listen(&self) -> io::Result<UnixListener> {
            UnixListener::bind(self.dir.join(self.me))
        }
        fn connect(&self, machine: &str) -> io::Result<Tunnel> {
            Ok(Tunnel::direct(UnixStream::connect(self.dir.join(machine))?))
        }
        fn retry_every(&self) -> Duration {
            Duration::ZERO
        }
    }

    /// A Circle where each machine's key is `key-` and its name.
    fn ring(me: &str, others: &[&str]) -> Option<Ring> {
        let peers: Vec<String> = others.iter().map(|o| format!(r#""{o}": {{"host_key": "key-{o}"}}"#)).collect();
        let peers = peers.join(",");
        ring::parse(&format!(r#"{{"self": {{"name": "{me}", "host_key": "key-{me}"}}, "peers": {{{peers}}}}}"#))
    }

    fn dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reach-net-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn start(dir: &std::path::Path, me: &'static str, others: &'static [&'static str], screens: &[&str]) -> (Net, events::EventRx) {
        let (tx, rx) = events::channel().unwrap();
        let screens = screens.iter().map(|s| format!("key-{s}")).collect();
        let config = Config::new(Arrangement::new(screens), ring(me, others));
        (Net::start(config, tx, Wire { dir: dir.to_path_buf(), me, others }).unwrap(), rx)
    }

    fn wait_for(rx: &events::EventRx, want: impl Fn(&Event) -> bool) -> Event {
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = rx.rx.recv_timeout(left).expect("timed out waiting for event");
            if want(&event) {
                return event;
            }
        }
    }

    #[test]
    fn two_machines_connect_and_exchange_messages() {
        let dir = dir("pair");
        let (b, rx_b) = start(&dir, "b", &["a"], &["a", "b"]);
        let (a, rx_a) = start(&dir, "a", &["b"], &["a", "b"]);

        wait_for(&rx_a, |e| matches!(e, Event::PeerUp(n) if n == "key-b"));
        wait_for(&rx_b, |e| matches!(e, Event::PeerUp(n) if n == "key-a"));

        assert!(a.send("key-b", Msg::Motion { dx: 1.0, dy: 2.0 }));
        let entries = crate::proto::Entries::new(vec![("text/plain;charset=utf-8".to_string(), vec![b'x'; 3 << 20])]);
        b.send_clipboard("key-a", Msg::Clipboard { origin: "b".into(), seq: 1, entries: entries.clone() }, 3 << 20);

        let got = wait_for(&rx_b, |e| matches!(e, Event::Net(..)));
        assert!(matches!(got, Event::Net(from, Msg::Motion { dx: 1.0, dy: 2.0 }) if from == "key-a"));
        let got = wait_for(&rx_a, |e| matches!(e, Event::Net(..)));
        assert!(matches!(got, Event::Net(from, Msg::Clipboard { entries: e, .. }) if from == "key-b" && e == entries));
        assert!(!a.send("nobody", Msg::Frame));
        assert_eq!(a.connected(), ["key-b"]);

        // Taking b out of a's Circle cuts it off, even mid-connection.
        a.set_config(Config::new(Arrangement::default(), ring("a", &["c"])), true);
        wait_for(&rx_a, |e| matches!(e, Event::PeerDown(n) if n == "key-b"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_later_key_dials_when_only_it_knows_the_arrangement() {
        let dir = dir("later");
        let (_a, rx_a) = start(&dir, "a", &["b"], &[]);
        let (b, rx_b) = start(&dir, "b", &["a"], &["a", "b"]);

        wait_for(&rx_b, |e| matches!(e, Event::PeerUp(n) if n == "key-a"));
        wait_for(&rx_a, |e| matches!(e, Event::PeerUp(n) if n == "key-b"));
        assert!(b.send("key-a", Msg::Arrangement { stamp: 5, screens: vec![] }));
        let got = wait_for(&rx_a, |e| matches!(e, Event::Net(..)));
        assert!(matches!(got, Event::Net(from, Msg::Arrangement { stamp: 5, .. }) if from == "key-b"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_machine_added_here_connects_right_away() {
        let dir = dir("added");
        let (_a, _rx_a) = start(&dir, "a", &["b"], &[]);
        let (b, rx_b) = start(&dir, "b", &["a"], &[]);
        let added = Instant::now();
        b.set_config(Config::new(Arrangement::new(vec!["key-a".into(), "key-b".into()]), ring("b", &["a"])), true);
        wait_for(&rx_b, |e| matches!(e, Event::PeerUp(n) if n == "key-a"));
        assert!(added.elapsed() < DIAL_CHECK_EVERY, "it took {:?}", added.elapsed());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lets_in_only_machines_in_its_circle() {
        let dir = dir("strangers");
        // "old" is still in the row, but has been taken out of the Circle.
        let (_net, _rx) = start(&dir, "desk", &["laptop"], &["desk", "old"]);
        let say_hello = |key: &str, version| {
            let mut stream = UnixStream::connect(dir.join("desk")).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            write_msg(&mut stream, &Msg::Hello { version, key: key.into(), clipboard: false }).unwrap();
            read_msg(&mut stream)
        };
        assert!(matches!(say_hello("key-laptop", VERSION).unwrap(), Msg::Hello { key, .. } if key == "key-desk"));
        for (key, version) in [("stranger", VERSION), ("old", VERSION), ("key-desk", VERSION), ("key-laptop", VERSION + 1)] {
            assert!(say_hello(key, version).is_err(), "{key} v{version} got a hello back");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_machine_that_stops_reading_is_cut_off() {
        let dir = dir("stalled");
        let (net, rx) = start(&dir, "desk", &["laptop"], &[]);
        let mut stream = UnixStream::connect(dir.join("desk")).unwrap();
        write_msg(&mut stream, &Msg::Hello { version: VERSION, key: "key-laptop".into(), clipboard: false }).unwrap();
        read_msg(&mut stream).unwrap();
        wait_for(&rx, |e| matches!(e, Event::PeerUp(_)));
        assert!((0..1_000_000).any(|_| !net.send("key-laptop", Msg::Frame)), "the queue keeps growing");
        wait_for(&rx, |e| matches!(e, Event::PeerDown(_)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn small_clipboard_uses_session_link_and_large_clipboard_never_blocks_input_when_dial_fails() {
        struct UnreachableDial {
            dir: PathBuf,
            me: &'static str,
            others: &'static [&'static str],
        }
        impl Carrier for UnreachableDial {
            fn ring(&self) -> Option<Ring> {
                ring(self.me, self.others)
            }
            fn listen(&self) -> io::Result<UnixListener> {
                UnixListener::bind(self.dir.join(self.me))
            }
            fn connect(&self, _machine: &str) -> io::Result<Tunnel> {
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "sshd disabled"))
            }
            fn retry_every(&self) -> Duration {
                Duration::from_secs(60)
            }
        }

        let dir = dir("clip-small-only");
        let (tx_a, rx_a) = events::channel().unwrap();
        let config_a = Config::new(
            Arrangement::new(vec!["key-a".into(), "key-b".into()]),
            ring("a", &["b"]),
        );
        let a = Net::start(
            config_a,
            tx_a,
            UnreachableDial { dir: dir.clone(), me: "a", others: &["b"] },
        )
        .unwrap();

        // Peer b dials into a (like macOS with sshd off dialing into Omarchy).
        let (_b, rx_b) = start(&dir, "b", &["a"], &["a", "b"]);
        wait_for(&rx_a, |e| matches!(e, Event::PeerUp(n) if n == "key-b"));
        wait_for(&rx_b, |e| matches!(e, Event::PeerUp(n) if n == "key-a"));

        // Clipboards <= SMALL (64 KiB) travel over the existing bidirectional session link.
        let small_entries = crate::proto::Entries::new(vec![("text/plain;charset=utf-8".to_string(), vec![b'a'; 1024])]);
        a.send_clipboard(
            "key-b",
            Msg::Clipboard { origin: "a".into(), seq: 7, entries: small_entries.clone() },
            1024,
        );
        let got = wait_for(&rx_b, |e| matches!(e, Event::Net(_, Msg::Clipboard { .. })));
        assert!(matches!(got, Event::Net(from, Msg::Clipboard { seq: 7, entries: e, .. }) if from == "key-a" && e == small_entries));

        // Clipboards > SMALL (64 KiB) never fall back onto the interactive input stream
        // when dedicated SSH dial fails, so key releases are never delayed.
        let big_size = crate::clip::SMALL + 4096;
        let big_entries = crate::proto::Entries::new(vec![("image/png".to_string(), vec![0x89u8; big_size])]);
        a.send_clipboard(
            "key-b",
            Msg::Clipboard { origin: "a".into(), seq: 8, entries: big_entries },
            big_size,
        );
        assert!(a.send("key-b", Msg::Key { key: 42, pressed: false }));
        let got_key = wait_for(&rx_b, |e| matches!(e, Event::Net(_, Msg::Key { .. })));
        assert!(matches!(got_key, Event::Net(from, Msg::Key { key: 42, pressed: false }) if from == "key-a"));
        assert!(
            rx_b.rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "large clipboard must not be sent inline over the input session link"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unarranged_peer_dials_circle_when_carrier_enables_dial_unarranged() {
        struct UnarrangedDialer {
            dir: PathBuf,
            me: &'static str,
            others: &'static [&'static str],
        }
        impl Carrier for UnarrangedDialer {
            fn ring(&self) -> Option<Ring> {
                ring(self.me, self.others)
            }
            fn listen(&self) -> io::Result<UnixListener> {
                UnixListener::bind(self.dir.join(self.me))
            }
            fn connect(&self, machine: &str) -> io::Result<Tunnel> {
                Ok(Tunnel::direct(UnixStream::connect(self.dir.join(machine))?))
            }
            fn retry_every(&self) -> Duration {
                Duration::ZERO
            }
            fn head_start(&self) -> Duration {
                Duration::ZERO
            }
            fn dial_unarranged(&self) -> bool {
                true
            }
        }

        let dir = dir("unarranged-dial");
        // Omarchy ("a") has the arrangement, Mac ("b") is unarranged and dials out.
        let (_a, rx_a) = start(&dir, "a", &["b"], &["a", "b"]);
        let (tx_b, rx_b) = events::channel().unwrap();
        let config_b = Config::new(Arrangement::default(), ring("b", &["a"]));
        let _b = Net::start(
            config_b,
            tx_b,
            UnarrangedDialer { dir: dir.clone(), me: "b", others: &["a"] },
        )
        .unwrap();

        wait_for(&rx_b, |e| matches!(e, Event::PeerUp(n) if n == "key-a"));
        wait_for(&rx_a, |e| matches!(e, Event::PeerUp(n) if n == "key-b"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
