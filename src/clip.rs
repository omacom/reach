//! Clipboard helpers: which formats to carry across, and moving bytes
//! through the pipes Wayland hands us.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::proto::Entries;

/// Offered alongside everything Reach puts on the clipboard, so it can
/// tell its own selections from ones copied locally.
pub const MARKER: &str = "application/x-reach";
pub const TEXT: &str = "text/plain;charset=utf-8";
const TEXT_SOURCES: [&str; 5] = [TEXT, "UTF8_STRING", "text/plain", "STRING", "TEXT"];
const TEXT_ALIASES: [&str; 4] = ["text/plain", "UTF8_STRING", "STRING", "TEXT"];
const KEPT_AS_IS: [&str; 3] = ["text/html", "text/uri-list", "x-special/gnome-copied-files"];

/// Password managers offer this beside a password, and clipboard histories skip those.
const SECRET: &str = "x-kde-passwordManagerHint";

pub const MAX_BYTES: usize = 64 << 20;
/// A bigger clipboard gets a connection of its own, so it can't hold up the mouse.
pub const SMALL: usize = 64 << 10;
pub const READ_TIMEOUT: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Identifies one clipboard value: the machine it was copied on, and a
/// counter there. Lets machines skip sending what the other side has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub origin: String,
    pub seq: u64,
}

/// Formats to read from a selection offering `mimes`: (offered type, type to send it as).
/// None for a password, which stays on the machine it was copied on.
pub fn pick(mimes: &[String]) -> Vec<(String, String)> {
    let has = |m: &str| mimes.iter().any(|x| x == m);
    let mut out = vec![];
    if has(SECRET) {
        return out;
    }
    if let Some(t) = TEXT_SOURCES.iter().find(|t| has(t)) {
        out.push((t.to_string(), TEXT.to_string()));
    }
    for m in KEPT_AS_IS {
        if has(m) {
            out.push((m.to_string(), m.to_string()));
        }
    }
    let image = if has("image/png") { Some("image/png") } else { mimes.iter().map(String::as_str).find(|m| m.starts_with("image/")) };
    if let Some(m) = image {
        out.push((m.to_string(), m.to_string()));
    }
    out
}

/// Whether another machine may put a format called `mime` on the clipboard here: only what `pick` sends.
fn known(mime: &str) -> bool {
    let image = mime.strip_prefix("image/").is_some_and(|kind| {
        !kind.is_empty() && kind.len() < 64 && kind.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    });
    mime == TEXT || KEPT_AS_IS.contains(&mime) || image
}

/// The clipboard another machine sent, if all of it is something Reach sends.
pub fn accept(entries: &Entries) -> bool {
    !entries.is_empty() && entries.iter().all(|(mime, _)| known(mime))
}

/// Everything to offer when putting `entries` on the clipboard.
pub fn offers(entries: &Entries) -> Vec<String> {
    let mut out: Vec<String> = entries.iter().map(|(m, _)| m.clone()).collect();
    if entries.iter().any(|(m, _)| m == TEXT) {
        out.extend(TEXT_ALIASES.iter().map(|s| s.to_string()));
    }
    out.push(MARKER.to_string());
    out
}

/// The data to hand over when an app asks for `mime`.
pub fn lookup<'a>(entries: &'a Entries, mime: &str) -> Option<&'a [u8]> {
    let mime = if TEXT_ALIASES.contains(&mime) { TEXT } else { mime };
    entries.iter().find(|(m, _)| m == mime).map(|(_, d)| d.as_slice())
}

/// Read a pipe to EOF, giving up at `deadline` or past `cap` bytes.
pub fn read_pipe(fd: OwnedFd, cap: usize, deadline: Instant) -> io::Result<Vec<u8>> {
    rustix::io::ioctl_fionbio(&fd, true)?;
    let mut file = File::from(fd);
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > cap {
                    return Err(io::Error::other("clipboard too large"));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "clipboard owner didn't answer"));
                }
                wait(&file, PollFlags::IN, left)?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Wait for `file` to be ready, for `timeout` at most. Returns whether it is.
fn wait(file: &File, ready: PollFlags, timeout: Duration) -> io::Result<bool> {
    let ts = Timespec { tv_sec: timeout.as_secs() as _, tv_nsec: timeout.subsec_nanos() as _ };
    Ok(poll(&mut [PollFd::new(file, ready)], Some(&ts))? > 0)
}

/// Write what `entries` has as `mime` to the pipe an app gave us, on a thread so a slow
/// reader can't stall Reach. One that stops reading is given up on.
pub fn write_pipe(fd: OwnedFd, entries: Entries, mime: String) {
    std::thread::spawn(move || -> io::Result<()> {
        rustix::io::ioctl_fionbio(&fd, true)?;
        let mut file = File::from(fd);
        let mut data = lookup(&entries, &mime).unwrap_or_default();
        while !data.is_empty() {
            match file.write(data) {
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if !wait(&file, PollFlags::OUT, WRITE_TIMEOUT)? {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_text_html_and_one_image() {
        let picked = pick(&s(&["TEXT", "UTF8_STRING", "text/html", "image/jpeg", "image/png", "application/x-foo"]));
        assert_eq!(
            picked,
            [
                ("UTF8_STRING".into(), TEXT.into()),
                ("text/html".into(), "text/html".into()),
                ("image/png".into(), "image/png".into())
            ]
        );
        assert_eq!(pick(&s(&["image/jpeg", "image/bmp"])), [("image/jpeg".into(), "image/jpeg".into())]);
        assert!(pick(&s(&["application/x-foo"])).is_empty());
        assert!(pick(&s(&["text/plain", "x-kde-passwordManagerHint"])).is_empty());
    }

    #[test]
    fn takes_only_formats_reach_sends() {
        let sent = |mimes: &[&str]| accept(&Entries::new(mimes.iter().map(|m| (m.to_string(), vec![])).collect()));
        assert!(sent(&[TEXT, "text/html", "image/svg+xml"]));
        for odd in ["text/plain\0", "image/png\0", "image/", "application/x-foo", MARKER, ""] {
            assert!(!sent(&[TEXT, odd]), "{odd:?}");
        }
        assert!(!sent(&[]));
    }

    #[test]
    fn offers_aliases_and_marker() {
        let entries = Entries::new(vec![(TEXT.into(), b"hi".to_vec())]);
        let offered = offers(&entries);
        assert!(offered.contains(&"UTF8_STRING".to_string()));
        assert_eq!(offered.last().unwrap(), MARKER);
        assert_eq!(lookup(&entries, "STRING"), Some(&b"hi"[..]));
        assert_eq!(lookup(&entries, "image/png"), None);
    }

    #[test]
    fn reads_pipes_with_cap_and_timeout() {
        // More than fits in a pipe, so it takes several writes.
        let big = vec![7; 1 << 20];
        let entries = Entries::new(vec![(TEXT.into(), big.clone())]);
        let soon = || Instant::now() + READ_TIMEOUT;
        let (r, w) = rustix::pipe::pipe().unwrap();
        write_pipe(w, entries.clone(), "STRING".into());
        assert!(read_pipe(r, 2 << 20, soon()).unwrap() == big);

        let (r, w) = rustix::pipe::pipe().unwrap();
        write_pipe(w, entries, TEXT.into());
        assert!(read_pipe(r, 10, soon()).is_err());

        let (r, _w) = rustix::pipe::pipe().unwrap();
        assert_eq!(read_pipe(r, 10, Instant::now() + Duration::from_millis(50)).unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
