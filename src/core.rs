//! Who has the cursor, and what to do when it reaches an edge.
//!
//! Every machine runs the same state machine. The machine whose physical
//! mouse and keyboard are in use is the *controller*: it captures its input
//! and forwards it to one *controlled* machine at a time. A controlled
//! machine that sees its cursor hit an edge asks the controller to move on
//! (`Cross`); the controller then either takes the cursor back or hands it
//! to the next machine in the row.
//!
//! This module is pure: it turns inputs into [`Action`]s and is driven by
//! the Wayland side, which carries them out.

use std::collections::HashSet;
use std::io;
use std::time::{Duration, Instant};

use crate::proto::Msg;

/// After the cursor arrives somewhere, ignore edges for a moment so it
/// can't bounce straight back.
const SETTLE: Duration = Duration::from_millis(250);
/// A controlled machine retries a crossing the controller didn't act on.
const CROSS_RETRY: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left = 0,
    Right = 1,
}

impl Side {
    pub fn opposite(self) -> Side {
        match self {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
        }
    }

    pub fn from_u8(v: u8) -> io::Result<Side> {
        match v {
            0 => Ok(Side::Left),
            1 => Ok(Side::Right),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "bad side")),
        }
    }
}

/// Machines in a row, left to right.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub screens: Vec<String>,
    pub me: String,
}

impl Layout {
    fn index(&self, name: &str) -> Option<usize> {
        self.screens.iter().position(|s| s == name)
    }

    /// Machines in `side` direction from `of`, nearest first.
    pub fn neighbors(&self, of: &str, side: Side) -> impl Iterator<Item = &str> {
        let slice: &[String] = match (self.index(of), side) {
            (Some(i), Side::Left) => &self.screens[..i],
            (Some(i), Side::Right) => &self.screens[i + 1..],
            (None, _) => &[],
        };
        let mut iter = slice.iter().map(String::as_str);
        std::iter::from_fn(move || match side {
            Side::Left => iter.next_back(),
            Side::Right => iter.next(),
        })
    }

    pub fn neighbor(&self, of: &str, side: Side) -> Option<&str> {
        self.neighbors(of, side).next()
    }

    /// Which side of `from` the machine `to` is on.
    pub fn side_of(&self, from: &str, to: &str) -> Option<Side> {
        let (a, b) = (self.index(from)?, self.index(to)?);
        (a != b).then_some(if b < a { Side::Left } else { Side::Right })
    }

    /// The edges of this machine that lead somewhere.
    pub fn my_edges(&self) -> Vec<Side> {
        [Side::Left, Side::Right].into_iter().filter(|s| self.neighbor(&self.me, *s).is_some()).collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    Idle,
    Controlling { target: String, session: u32 },
    Controlled { by: String, session: u32, crossing: Option<Instant> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Lock the local pointer and grab the keyboard.
    StartCapture,
    /// Give the local pointer and keyboard back.
    StopCapture,
    /// Put the local cursor just inside the `side` edge, `y` (0..1) down it.
    Warp { side: Side, y: f32 },
    Send { to: String, msg: Msg },
    /// Send `Msg::Enter` (the Wayland side attaches the keymap).
    Enter { to: String, session: u32, side: Side, y: f32 },
    /// Start accepting forwarded input, using this keymap.
    BeginControlled { keymap: Vec<u8> },
    /// Stop accepting forwarded input and release anything still held.
    EndControlled,
    /// Make sure `to` has this machine's clipboard.
    PushClipboard { to: String },
}

pub struct Core {
    pub layout: Layout,
    role: Role,
    connected: HashSet<String>,
    settle_until: Option<Instant>,
    next_session: u32,
}

impl Core {
    pub fn new(layout: Layout, first_session: u32) -> Core {
        Core { layout, role: Role::Idle, connected: HashSet::new(), settle_until: None, next_session: first_session }
    }

    #[cfg(test)]
    pub fn role(&self) -> &Role {
        &self.role
    }

    pub fn controlling(&self) -> Option<&str> {
        match &self.role {
            Role::Controlling { target, .. } => Some(target),
            _ => None,
        }
    }

    pub fn controlled_by(&self) -> Option<&str> {
        match &self.role {
            Role::Controlled { by, .. } => Some(by),
            _ => None,
        }
    }

    fn me(&self) -> String {
        self.layout.me.clone()
    }

    fn session(&mut self) -> u32 {
        self.next_session = self.next_session.wrapping_add(1);
        self.next_session
    }

    fn settle(&mut self, now: Instant) {
        self.settle_until = Some(now + SETTLE);
    }

    pub fn peer_up(&mut self, name: &str) {
        self.connected.insert(name.to_string());
    }

    /// Nearest connected machine on `side` of this machine.
    pub fn reachable_neighbor(&self, side: Side) -> Option<&str> {
        self.layout.neighbors(&self.layout.me, side).find(|&peer| self.connected.contains(peer))
    }

    /// Nearest reachable machine in `side` direction from `of` (either a connected peer or this machine).
    fn reachable_from(&self, of: &str, side: Side) -> Option<&str> {
        self.layout
            .neighbors(of, side)
            .find(|&peer| peer != of && (peer == self.layout.me || self.connected.contains(peer)))
    }

    pub fn peer_down(&mut self, name: &str, now: Instant) -> Vec<Action> {
        self.connected.remove(name);
        match &self.role {
            Role::Controlling { target, .. } if target == name => {
                self.role = Role::Idle;
                self.settle(now);
                vec![Action::StopCapture]
            }
            Role::Controlled { by, .. } if by == name => {
                self.role = Role::Idle;
                vec![Action::EndControlled]
            }
            _ => vec![],
        }
    }

    /// The local cursor touched the `side` edge, `y` (0..1) down it.
    pub fn edge(&mut self, side: Side, y: f32, now: Instant) -> Vec<Action> {
        if self.settle_until.is_some_and(|t| now < t) {
            return vec![];
        }
        let Some(neighbor) = self.reachable_neighbor(side).map(str::to_string) else {
            return vec![];
        };
        match &mut self.role {
            Role::Idle => {
                let session = self.session();
                self.role = Role::Controlling { target: neighbor.clone(), session };
                vec![
                    Action::StartCapture,
                    Action::Enter { to: neighbor.clone(), session, side: side.opposite(), y },
                    Action::PushClipboard { to: neighbor },
                ]
            }
            Role::Controlling { .. } => vec![],
            Role::Controlled { by, session, crossing } => {
                if crossing.is_some_and(|t| now < t + CROSS_RETRY) {
                    return vec![];
                }
                *crossing = Some(now);
                vec![Action::Send { to: by.clone(), msg: Msg::Cross { session: *session, to: neighbor, y } }]
            }
        }
    }

    /// The release hotkey was pressed on this machine.
    pub fn release(&mut self, now: Instant) -> Vec<Action> {
        let Role::Controlling { target, session } = &self.role else {
            return vec![];
        };
        let actions = vec![
            Action::StopCapture,
            Action::Send { to: target.clone(), msg: Msg::Leave { session: *session, next: self.me() } },
        ];
        self.role = Role::Idle;
        self.settle(now);
        actions
    }

    /// The row changed, so nobody controls anybody until a cursor crosses again.
    pub fn reset(&mut self, now: Instant) -> Vec<Action> {
        if self.controlled_by().is_none() {
            return self.release(now);
        }
        self.role = Role::Idle;
        self.settle(now);
        vec![Action::EndControlled]
    }

    /// A control message (`Enter`, `Leave`, `Cross`) arrived from `from`.
    pub fn message(&mut self, from: &str, msg: Msg, now: Instant) -> Vec<Action> {
        match msg {
            Msg::Enter { session, side, y, keymap } => {
                let mut actions = vec![];
                match &self.role {
                    // Someone else's mouse reached us while ours was away.
                    Role::Controlling { target, session } => {
                        actions.push(Action::StopCapture);
                        actions.push(Action::Send {
                            to: target.clone(),
                            msg: Msg::Leave { session: *session, next: self.me() },
                        });
                    }
                    Role::Controlled { .. } => actions.push(Action::EndControlled),
                    Role::Idle => {}
                }
                self.role = Role::Controlled { by: from.to_string(), session, crossing: None };
                self.settle(now);
                actions.push(Action::BeginControlled { keymap });
                actions.push(Action::Warp { side, y });
                actions
            }
            Msg::Leave { session, next } => match &self.role {
                Role::Controlled { by, session: s, .. } if by == from && *s == session => {
                    self.role = Role::Idle;
                    self.settle(now);
                    let mut actions = vec![Action::EndControlled];
                    if next != self.layout.me {
                        actions.push(Action::PushClipboard { to: next });
                    }
                    actions
                }
                _ => vec![],
            },
            Msg::Cross { session, to, y } => {
                let Role::Controlling { target, session: s } = &self.role else {
                    return vec![];
                };
                if target != from || *s != session {
                    return vec![];
                }
                let Some(dir) = self.layout.side_of(from, &to) else {
                    return vec![];
                };
                let Some(next) = self.reachable_from(from, dir).map(str::to_string) else {
                    return vec![];
                };
                let side = dir.opposite();
                if next == self.layout.me {
                    self.role = Role::Idle;
                    self.settle(now);
                    return vec![
                        Action::StopCapture,
                        Action::Warp { side, y },
                        Action::Send { to: from.to_string(), msg: Msg::Leave { session, next } },
                    ];
                }
                let next_session = self.session();
                self.role = Role::Controlling { target: next.clone(), session: next_session };
                vec![
                    Action::Send { to: from.to_string(), msg: Msg::Leave { session, next: next.clone() } },
                    Action::Enter { to: next, session: next_session, side, y },
                ]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core(me: &str) -> Core {
        let layout = Layout { screens: vec!["a".into(), "b".into(), "c".into()], me: me.into() };
        let mut c = Core::new(layout, 100);
        for p in ["a", "b", "c"] {
            if p != me {
                c.peer_up(p);
            }
        }
        c
    }

    fn later(t: Instant) -> Instant {
        t + Duration::from_secs(1)
    }

    fn sends(actions: &[Action]) -> Vec<(String, Msg)> {
        actions
            .iter()
            .filter_map(|a| match a {
                Action::Send { to, msg } => Some((to.clone(), msg.clone())),
                Action::Enter { to, session, side, y } => {
                    Some((to.clone(), Msg::Enter { session: *session, side: *side, y: *y, keymap: vec![] }))
                }
                _ => None,
            })
            .collect()
    }

    /// Deliver every message from `actions` to the right machine, recursively.
    fn deliver(machines: &mut [&mut Core], from: &str, actions: Vec<Action>, now: Instant, log: &mut Vec<String>) {
        for (to, msg) in sends(&actions) {
            log.push(format!("{from}->{to}: {msg:?}"));
            let m = machines.iter_mut().find(|m| m.layout.me == to).unwrap();
            let next = m.message(from, msg, now);
            for a in &next {
                if let Action::Warp { side, .. } = a {
                    log.push(format!("{to} warp {side:?}"));
                }
            }
            let name = m.layout.me.clone();
            deliver(machines, &name, next, now, log);
        }
    }

    #[test]
    fn layout_neighbors() {
        let c = core("b");
        assert_eq!(c.layout.neighbor("b", Side::Left), Some("a"));
        assert_eq!(c.layout.neighbor("b", Side::Right), Some("c"));
        assert_eq!(c.layout.neighbor("a", Side::Left), None);
        assert_eq!(c.layout.side_of("a", "c"), Some(Side::Right));
        assert_eq!(c.layout.side_of("c", "b"), Some(Side::Left));
        assert_eq!(core("a").layout.my_edges(), [Side::Right]);
        assert_eq!(core("b").layout.my_edges(), [Side::Left, Side::Right]);
    }

    #[test]
    fn walk_across_the_row_and_back() {
        let t0 = Instant::now();
        let (mut a, mut b, mut c) = (core("a"), core("b"), core("c"));
        let mut log = vec![];

        // a's cursor hits its right edge: a captures, b becomes controlled.
        let acts = a.edge(Side::Right, 0.5, t0);
        assert_eq!(acts[0], Action::StartCapture);
        assert!(acts.contains(&Action::PushClipboard { to: "b".into() }));
        deliver(&mut [&mut a, &mut b, &mut c], "a", acts, t0, &mut log);
        assert_eq!(a.controlling(), Some("b"));
        assert_eq!(b.controlled_by(), Some("a"));
        assert!(log.contains(&"b warp Left".to_string()));

        // b's cursor hits its right edge: a hands control to c.
        let t1 = later(t0);
        let acts = b.edge(Side::Right, 0.3, t1);
        deliver(&mut [&mut a, &mut b, &mut c], "b", acts, t1, &mut log);
        assert_eq!(a.controlling(), Some("c"));
        assert_eq!(b.role(), &Role::Idle);
        assert_eq!(c.controlled_by(), Some("a"));
        assert!(log.contains(&"c warp Left".to_string()));

        // c walks back left into b.
        let t2 = later(t1);
        let acts = c.edge(Side::Left, 0.9, t2);
        deliver(&mut [&mut a, &mut b, &mut c], "c", acts, t2, &mut log);
        assert_eq!(a.controlling(), Some("b"));
        assert!(log.contains(&"b warp Right".to_string()));

        // b walks back left into a: a releases capture and warps.
        let t3 = later(t2);
        let acts = b.edge(Side::Left, 0.1, t3);
        deliver(&mut [&mut a, &mut b, &mut c], "b", acts, t3, &mut log);
        assert_eq!(a.role(), &Role::Idle);
        assert_eq!(b.role(), &Role::Idle);
        assert!(log.contains(&"a warp Right".to_string()), "{log:#?}");
    }

    #[test]
    fn controlled_machine_hands_clipboard_to_next() {
        let t0 = Instant::now();
        let mut b = core("b");
        b.message("a", Msg::Enter { session: 5, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        let acts = b.message("a", Msg::Leave { session: 5, next: "c".into() }, later(t0));
        assert_eq!(acts, [Action::EndControlled, Action::PushClipboard { to: "c".into() }]);

        b.message("a", Msg::Enter { session: 6, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        let acts = b.message("a", Msg::Leave { session: 6, next: "b".into() }, later(t0));
        assert_eq!(acts, [Action::EndControlled]);
    }

    #[test]
    fn ignores_edges_while_settling_and_unconnected_neighbors() {
        let t0 = Instant::now();
        let mut b = core("b");
        b.message("a", Msg::Enter { session: 1, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        assert!(b.edge(Side::Left, 0.5, t0 + Duration::from_millis(10)).is_empty());

        let mut a = core("a");
        a.peer_down("b", t0);
        a.peer_down("c", t0);
        assert!(a.edge(Side::Right, 0.5, t0).is_empty());
        assert!(a.edge(Side::Left, 0.5, t0).is_empty());
    }

    #[test]
    fn skips_an_offline_machine_in_the_middle() {
        let t0 = Instant::now();
        let (mut a, mut b, mut c) = (core("a"), core("b"), core("c"));
        let mut log = vec![];

        a.peer_down("b", t0);
        c.peer_down("b", t0);
        assert_eq!(a.reachable_neighbor(Side::Right), Some("c"));
        assert_eq!(c.reachable_neighbor(Side::Left), Some("a"));

        // a crosses past offline b directly onto c.
        let acts = a.edge(Side::Right, 0.4, later(t0));
        assert!(acts.contains(&Action::PushClipboard { to: "c".into() }));
        deliver(&mut [&mut a, &mut b, &mut c], "a", acts, later(t0), &mut log);
        assert_eq!(a.controlling(), Some("c"));
        assert_eq!(c.controlled_by(), Some("a"));
        assert!(log.contains(&"c warp Left".to_string()));

        // c crosses back left directly onto a.
        let t1 = later(later(t0));
        let acts = c.edge(Side::Left, 0.6, t1);
        deliver(&mut [&mut a, &mut b, &mut c], "c", acts, t1, &mut log);
        assert_eq!(a.role(), &Role::Idle);
        assert_eq!(c.role(), &Role::Idle);
        assert!(log.contains(&"a warp Right".to_string()));

        // Once b reconnects, a enters b again.
        let t2 = later(t1);
        a.peer_up("b");
        c.peer_up("b");
        let acts = a.edge(Side::Right, 0.5, t2);
        deliver(&mut [&mut a, &mut b, &mut c], "a", acts, t2, &mut log);
        assert_eq!(a.controlling(), Some("b"));
        assert_eq!(b.controlled_by(), Some("a"));
    }

    #[test]
    fn middle_disconnect_mid_control_does_not_trap_cursor() {
        let t0 = Instant::now();
        let (mut a, mut b, mut c) = (core("a"), core("b"), core("c"));
        let mut log = vec![];

        let acts = a.edge(Side::Right, 0.5, t0);
        deliver(&mut [&mut a, &mut b, &mut c], "a", acts, t0, &mut log);
        let t1 = later(t0);
        let acts = b.edge(Side::Right, 0.5, t1);
        deliver(&mut [&mut a, &mut b, &mut c], "b", acts, t1, &mut log);
        assert_eq!(a.controlling(), Some("c"));
        assert_eq!(c.controlled_by(), Some("a"));

        // b disconnects while a controls c; c still has a reachable left edge back to a.
        a.peer_down("b", t1);
        c.peer_down("b", t1);
        assert_eq!(c.reachable_neighbor(Side::Left), Some("a"));

        let t2 = later(t1);
        let acts = c.edge(Side::Left, 0.25, t2);
        deliver(&mut [&mut a, &mut b, &mut c], "c", acts, t2, &mut log);
        assert_eq!(a.role(), &Role::Idle);
        assert_eq!(c.role(), &Role::Idle);
        assert!(log.contains(&"a warp Right".to_string()));
    }

    #[test]
    fn cross_skips_peer_controller_is_not_connected_to() {
        let t0 = Instant::now();
        let (mut a, mut b, mut c) = (core("a"), core("b"), core("c"));
        let mut log = vec![];

        // a controls c; b drops on a before c notices, so c still asks to cross to b.
        let acts = a.edge(Side::Right, 0.5, t0);
        deliver(&mut [&mut a, &mut b, &mut c], "a", acts, t0, &mut log);
        let t1 = later(t0);
        let acts = b.edge(Side::Right, 0.5, t1);
        deliver(&mut [&mut a, &mut b, &mut c], "b", acts, t1, &mut log);
        a.peer_down("b", t1);

        let t2 = later(t1);
        let acts = c.edge(Side::Left, 0.3, t2);
        assert_eq!(sends(&acts), [("a".to_string(), Msg::Cross { session: 102, to: "b".into(), y: 0.3 })]);
        deliver(&mut [&mut a, &mut b, &mut c], "c", acts, t2, &mut log);
        assert_eq!(a.role(), &Role::Idle);
        assert_eq!(c.role(), &Role::Idle);

        // In a 4-machine row, crossing right from b skips offline c onto d.
        let layout = Layout { screens: vec!["a".into(), "b".into(), "c".into(), "d".into()], me: "a".into() };
        let mut a4 = Core::new(layout, 200);
        a4.peer_up("b");
        a4.peer_up("d");
        a4.edge(Side::Right, 0.5, t0);
        let acts = a4.message("b", Msg::Cross { session: 201, to: "c".into(), y: 0.7 }, later(t0));
        assert_eq!(a4.controlling(), Some("d"));
        assert_eq!(
            sends(&acts),
            [
                ("b".to_string(), Msg::Leave { session: 201, next: "d".into() }),
                ("d".to_string(), Msg::Enter { session: 202, side: Side::Left, y: 0.7, keymap: vec![] }),
            ]
        );

        // Crossing toward a side with no connected machine does nothing.
        let mut a3 = core("a");
        a3.peer_down("c", t0);
        a3.edge(Side::Right, 0.5, t0);
        let acts = a3.message("b", Msg::Cross { session: 101, to: "c".into(), y: 0.5 }, later(t0));
        assert!(acts.is_empty());
        assert_eq!(a3.controlling(), Some("b"));
    }

    #[test]
    fn cross_is_retried_but_not_spammed() {
        let t0 = Instant::now();
        let mut b = core("b");
        b.message("a", Msg::Enter { session: 1, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        let t1 = later(t0);
        assert_eq!(sends(&b.edge(Side::Right, 0.5, t1)).len(), 1);
        assert!(b.edge(Side::Right, 0.5, t1 + Duration::from_millis(100)).is_empty());
        assert_eq!(sends(&b.edge(Side::Right, 0.5, t1 + Duration::from_millis(600))).len(), 1);
    }

    #[test]
    fn hotkey_and_disconnect_release_capture() {
        let t0 = Instant::now();
        let mut a = core("a");
        a.edge(Side::Right, 0.5, t0);
        let acts = a.release(later(t0));
        assert_eq!(acts[0], Action::StopCapture);
        assert_eq!(sends(&acts), [("b".to_string(), Msg::Leave { session: 101, next: "a".into() })]);
        assert_eq!(a.role(), &Role::Idle);

        let t1 = later(later(t0));
        a.edge(Side::Right, 0.5, t1);
        assert_eq!(a.peer_down("b", t1), [Action::StopCapture]);
        assert_eq!(a.role(), &Role::Idle);

        let mut b = core("b");
        b.message("a", Msg::Enter { session: 1, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        assert_eq!(b.peer_down("a", t0), [Action::EndControlled]);
    }

    #[test]
    fn stale_messages_are_ignored() {
        let t0 = Instant::now();
        let mut a = core("a");
        a.edge(Side::Right, 0.5, t0);
        assert!(a.message("b", Msg::Cross { session: 99, to: "a".into(), y: 0.5 }, t0).is_empty());
        assert!(a.message("c", Msg::Cross { session: 101, to: "a".into(), y: 0.5 }, t0).is_empty());
        let mut b = core("b");
        b.message("a", Msg::Enter { session: 1, side: Side::Left, y: 0.5, keymap: vec![] }, t0);
        assert!(b.message("a", Msg::Leave { session: 2, next: "a".into() }, t0).is_empty());
        assert_eq!(b.controlled_by(), Some("a"));
    }

    #[test]
    fn being_entered_while_controlling_gives_up_our_target() {
        let t0 = Instant::now();
        let mut b = core("b");
        b.edge(Side::Right, 0.5, t0);
        assert_eq!(b.controlling(), Some("c"));
        let acts = b.message("a", Msg::Enter { session: 9, side: Side::Left, y: 0.5, keymap: vec![] }, later(t0));
        assert_eq!(acts[0], Action::StopCapture);
        assert_eq!(sends(&acts)[0], ("c".to_string(), Msg::Leave { session: 101, next: "b".into() }));
        assert_eq!(b.controlled_by(), Some("a"));
    }
}
