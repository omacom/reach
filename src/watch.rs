//! Watch Reach's config and the Circle, so a new arrangement from the Reach panel or
//! `reach arrange`, or a machine renamed or removed, takes effect right away.

use std::path::Path;
use std::thread;

use crate::events::{Event, EventTx};
#[cfg(target_os = "linux")]
use crate::info;

/// Reload when the file at `path` changes, or first appears.
#[cfg(target_os = "linux")]
pub fn file(path: &Path, events: EventTx) {
    use rustix::fs::inotify::{self, CreateFlags, WatchFlags};

    let Some(dir) = path.parent().map(Path::to_path_buf) else { return };
    let Some(name) = path.file_name().map(|n| n.as_encoded_bytes().to_vec()) else { return };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        info!("can't watch {}: {e}", dir.display());
        return;
    }
    let watch = inotify::init(CreateFlags::CLOEXEC).and_then(|fd| {
        let flags = WatchFlags::CLOSE_WRITE | WatchFlags::MOVED_TO | WatchFlags::DELETE | WatchFlags::MOVED_FROM;
        inotify::add_watch(&fd, &dir, flags).map(|_| fd)
    });
    let fd = match watch {
        Ok(fd) => fd,
        Err(e) => {
            info!("can't watch {}: {e}; restart Reach after a change there", dir.display());
            return;
        }
    };
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = rustix::io::read(&fd, &mut buf) {
            if n == 0 {
                break;
            }
            // Only the file itself: the lock and temporary files beside it
            // change on every save, including one that fails and is retried.
            if names(&buf[..n]).any(|changed| changed == name.as_slice()) {
                events.send(Event::ConfigChanged);
            }
        }
    });
}

/// Reload when the file at `path` changes, or first appears (non-Linux polling fallback).
#[cfg(not(target_os = "linux"))]
pub fn file(path: &Path, events: EventTx) {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, SystemTime};

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Stamp {
        ino: u64,
        len: u64,
        mtime: Option<SystemTime>,
    }

    fn stat(path: &Path) -> Option<Stamp> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Stamp { ino: meta.ino(), len: meta.len(), mtime: meta.modified().ok() })
    }

    let path = path.to_path_buf();
    thread::spawn(move || {
        let mut last = stat(&path);
        loop {
            thread::sleep(Duration::from_secs(1));
            let current = stat(&path);
            if current != last {
                last = current;
                events.send(Event::ConfigChanged);
            }
        }
    });
}

/// The file names in a buffer of inotify events: each is a 16-byte header
/// (wd, mask, cookie, len) and then `len` bytes of NUL-padded name.
#[cfg(target_os = "linux")]
fn names(buf: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = buf;
    std::iter::from_fn(move || {
        if rest.len() < 16 {
            return None;
        }
        let len = u32::from_ne_bytes(rest[12..16].try_into().unwrap()) as usize;
        let end = (16 + len).min(rest.len());
        let raw = &rest[16..end];
        rest = &rest[end..];
        Some(raw.split(|b| *b == 0).next().unwrap_or_default())
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn event(name: &str) -> Vec<u8> {
        let padded = (name.len() + 1).div_ceil(16) * 16;
        let mut e = vec![0u8; 12];
        e.extend_from_slice(&(padded as u32).to_ne_bytes());
        e.extend_from_slice(name.as_bytes());
        e.resize(16 + padded, 0);
        e
    }

    #[test]
    fn reads_names_out_of_events() {
        let mut buf = event("config.toml.lock");
        buf.extend(event("config.toml"));
        buf.extend(event(""));
        let names: Vec<&[u8]> = names(&buf).collect();
        assert_eq!(names, [b"config.toml.lock".as_slice(), b"config.toml", b""]);
    }
}
