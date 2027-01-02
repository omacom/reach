//! Hyprland IPC: monitor layout, cursor warping, and monitor change events.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use serde::Deserialize;

use crate::core::Side;
use crate::events::{Event, EventTx};
use crate::info;

/// How far inside an edge a warped cursor lands, in logical pixels. The
/// edge strip itself is 1px wide, so this keeps the cursor just off it.
const INSET: i32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Deserialize)]
struct MonitorJson {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f64,
    #[serde(default)]
    transform: i32,
    #[serde(default)]
    disabled: bool,
}

#[derive(Clone)]
pub struct Hypr {
    dir: PathBuf,
}

impl Hypr {
    #[cfg(test)]
    pub fn dummy() -> Hypr {
        Hypr { dir: PathBuf::new() }
    }

    pub fn locate() -> io::Result<Hypr> {
        let runtime = PathBuf::from(
            std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| io::Error::other("XDG_RUNTIME_DIR isn't set"))?,
        );
        let base = runtime.join("hypr");
        if let Some(sig) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|s| !s.is_empty()) {
            return Ok(Hypr { dir: base.join(sig) });
        }
        // Not started from Hyprland (e.g. a bare systemd unit): use the newest instance.
        let newest = std::fs::read_dir(&base)?
            .flatten()
            .filter(|e| e.path().join(".socket.sock").exists())
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .ok_or_else(|| io::Error::other("Hyprland doesn't seem to be running"))?;
        Ok(Hypr { dir: newest.path() })
    }

    fn request(&self, command: &str) -> io::Result<String> {
        let mut sock = UnixStream::connect(self.dir.join(".socket.sock"))?;
        sock.set_read_timeout(Some(Duration::from_secs(2)))?;
        sock.write_all(command.as_bytes())?;
        let mut reply = String::new();
        sock.read_to_string(&mut reply)?;
        Ok(reply)
    }

    pub fn monitors(&self) -> io::Result<Vec<Monitor>> {
        parse_monitors(&self.request("j/monitors")?)
    }

    pub fn move_cursor(&self, x: i32, y: i32) -> io::Result<()> {
        // Lua-config Hyprland (0.57+) first, then the classic dispatcher syntax.
        let lua = self.request(&format!("dispatch hl.dsp.cursor.move({{ x = {x}, y = {y} }})"))?;
        if lua.trim() == "ok" {
            return Ok(());
        }
        let classic = self.request(&format!("dispatch movecursor {x} {y}"))?;
        if classic.trim() == "ok" {
            return Ok(());
        }
        Err(io::Error::other(format!("Hyprland refused to move the cursor: {}", lua.trim())))
    }

    /// Put the cursor just inside this machine's `side` edge, `y` (0..1) down it.
    pub fn warp(&self, side: Side, y: f32) -> io::Result<()> {
        let monitors = self.monitors()?;
        let m = edge_monitor(&monitors, side).ok_or_else(|| io::Error::other("no monitors"))?;
        let (x, y) = warp_point(m, side, y);
        self.move_cursor(x, y)
    }

    /// Watch for monitors coming, going, or being reconfigured.
    pub fn watch(&self, events: EventTx) {
        let path = self.dir.join(".socket2.sock");
        thread::spawn(move || {
            loop {
                match UnixStream::connect(&path) {
                    Ok(sock) => {
                        for line in BufReader::new(sock).lines() {
                            let Ok(line) = line else { break };
                            let name = line.split(">>").next().unwrap_or("");
                            if matches!(name, "monitoradded" | "monitoraddedv2" | "monitorremoved" | "configreloaded") {
                                events.send(Event::Monitors);
                            }
                        }
                    }
                    Err(e) => info!("can't watch Hyprland events: {e}"),
                }
                thread::sleep(Duration::from_secs(2));
            }
        });
    }
}

pub fn parse_monitors(json: &str) -> io::Result<Vec<Monitor>> {
    let raw: Vec<MonitorJson> = serde_json::from_str(json).map_err(io::Error::other)?;
    Ok(raw
        .into_iter()
        .filter(|m| !m.disabled)
        .map(|m| {
            // Layout coordinates are logical: scaled, and rotated if the transform turns the monitor sideways.
            let (w, h) = if m.transform % 2 == 1 { (m.height, m.width) } else { (m.width, m.height) };
            let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
            Monitor {
                name: m.name,
                x: m.x,
                y: m.y,
                width: (w as f64 / scale).round() as i32,
                height: (h as f64 / scale).round() as i32,
            }
        })
        .collect())
}

/// The monitor that forms this machine's outer edge on `side`.
pub fn edge_monitor(monitors: &[Monitor], side: Side) -> Option<&Monitor> {
    match side {
        Side::Left => monitors.iter().min_by_key(|m| (m.x, m.y)),
        Side::Right => monitors.iter().max_by_key(|m| (m.x + m.width, -m.y)),
    }
}

pub fn warp_point(m: &Monitor, side: Side, y: f32) -> (i32, i32) {
    let x = match side {
        Side::Left => m.x + INSET,
        Side::Right => m.x + m.width - 1 - INSET,
    };
    let y = m.y + (y.clamp(0.0, 1.0) * (m.height - 1) as f32).round() as i32;
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    const JSON: &str = r#"[
        {"name": "eDP-1", "x": 0, "y": 0, "width": 2880, "height": 1920, "scale": 2.0, "transform": 0, "disabled": false},
        {"name": "DP-1", "x": 1440, "y": -200, "width": 3840, "height": 2160, "scale": 1.5, "transform": 1, "disabled": false},
        {"name": "HDMI-A-1", "x": 9000, "y": 0, "width": 1920, "height": 1080, "scale": 1.0, "transform": 0, "disabled": true}
    ]"#;

    #[test]
    fn logical_sizes_and_edges() {
        let ms = parse_monitors(JSON).unwrap();
        assert_eq!(ms.len(), 2);
        assert_eq!((ms[0].width, ms[0].height), (1440, 960));
        assert_eq!((ms[1].width, ms[1].height), (1440, 2560));
        assert_eq!(edge_monitor(&ms, Side::Left).unwrap().name, "eDP-1");
        assert_eq!(edge_monitor(&ms, Side::Right).unwrap().name, "DP-1");
    }

    #[test]
    fn warp_points_land_inside_the_edge() {
        let ms = parse_monitors(JSON).unwrap();
        assert_eq!(warp_point(&ms[0], Side::Left, 0.5), (3, 480));
        assert_eq!(warp_point(&ms[1], Side::Right, 0.0), (1440 + 1440 - 4, -200));
        assert_eq!(warp_point(&ms[1], Side::Right, 7.0), (2876, -200 + 2559));
    }
}
