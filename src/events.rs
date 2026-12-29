//! Events from background threads into the Wayland loop. Each send also
//! writes a byte to a socket the loop polls, so it wakes up right away.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use crate::clip::Tag;
use crate::proto::{Entries, Msg};

pub enum Event {
    PeerUp(String),
    PeerDown(String),
    Net(String, Msg),
    /// Clipboard contents read for sending to a peer.
    ClipboardRead { to: String, tag: Tag, entries: Entries },
    /// A clipboard on its way to a peer didn't get there.
    ClipboardLost { to: String, tag: Tag },
    /// Hyprland's monitors changed.
    Monitors,
    /// Something in the config directory changed.
    ConfigChanged,
    /// What Circle says about your machines changed.
    Circle(crate::nearby::Circle),
}

#[derive(Clone)]
pub struct EventTx {
    tx: Sender<Event>,
    wake: Arc<UnixStream>,
}

impl EventTx {
    pub fn send(&self, event: Event) {
        if self.tx.send(event).is_ok() {
            let _ = (&*self.wake).write(&[1]);
        }
    }
}

pub struct EventRx {
    pub rx: Receiver<Event>,
    pub wake: UnixStream,
}

impl EventRx {
    pub fn drain_wake(&mut self) {
        let mut buf = [0u8; 256];
        while matches!(self.wake.read(&mut buf), Ok(n) if n > 0) {}
    }
}

pub fn channel() -> std::io::Result<(EventTx, EventRx)> {
    let (a, b) = UnixStream::pair()?;
    a.set_nonblocking(true)?;
    b.set_nonblocking(true)?;
    let (tx, rx) = mpsc::channel();
    Ok((EventTx { tx, wake: Arc::new(a) }, EventRx { rx, wake: b }))
}
