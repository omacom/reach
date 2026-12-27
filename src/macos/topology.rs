//! CoreGraphics display topology and virtual desktop edge geometry for macOS.

use std::ptr;

use crate::core::Side;
use crate::macos::ffi;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self { x, y, width, height }
    }

    pub fn min_x(&self) -> f64 {
        self.x
    }

    pub fn min_y(&self) -> f64 {
        self.y
    }

    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }

    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }

    pub fn contains(&self, p: Point) -> bool {
        p.x >= self.min_x() && p.x < self.max_x() && p.y >= self.min_y() && p.y < self.max_y()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: u32,
    pub bounds: Rect,
    pub scale: f64,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VirtualDesktop {
    pub bounds: Rect,
    pub displays: Vec<Display>,
}

impl VirtualDesktop {
    pub fn from_displays(displays: Vec<Display>) -> Self {
        if displays.is_empty() {
            return Self { bounds: Rect::new(0.0, 0.0, 1920.0, 1080.0), displays };
        }
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for d in &displays {
            min_x = min_x.min(d.bounds.min_x());
            min_y = min_y.min(d.bounds.min_y());
            max_x = max_x.max(d.bounds.max_x());
            max_y = max_y.max(d.bounds.max_y());
        }
        Self {
            bounds: Rect::new(min_x, min_y, (max_x - min_x).max(1.0), (max_y - min_y).max(1.0)),
            displays,
        }
    }

    /// Query active macOS displays via CoreGraphics.
    pub fn query() -> Result<Self, String> {
        unsafe {
            let mut count: u32 = 0;
            let err = ffi::CGGetActiveDisplayList(0, ptr::null_mut(), &mut count);
            if err != ffi::kCGErrorSuccess {
                return Err(format!("CGGetActiveDisplayList(count) failed with CGError {err}"));
            }
            if count == 0 {
                return Err("no active macOS displays reported by CoreGraphics".into());
            }
            let mut ids = vec![0u32; count as usize];
            let err = ffi::CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count);
            if err != ffi::kCGErrorSuccess {
                return Err(format!("CGGetActiveDisplayList(list) failed with CGError {err}"));
            }
            ids.truncate(count as usize);

            let main_id = ffi::CGMainDisplayID();
            let mut displays = Vec::with_capacity(ids.len());
            for id in ids {
                let r = ffi::CGDisplayBounds(id);
                let scale = {
                    let mode = ffi::CGDisplayCopyDisplayMode(id);
                    if !mode.is_null() {
                        let px_w = ffi::CGDisplayModeGetPixelWidth(mode) as f64;
                        ffi::CGDisplayModeRelease(mode);
                        if r.size.width > 0.0 && px_w > 0.0 {
                            (px_w / r.size.width).max(1.0)
                        } else {
                            1.0
                        }
                    } else {
                        1.0
                    }
                };
                displays.push(Display {
                    id,
                    bounds: Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height),
                    scale,
                    is_primary: id == main_id,
                });
            }
            Ok(Self::from_displays(displays))
        }
    }

    /// Clamp a point into the closest active display's logical bounds.
    pub fn clamp(&self, p: Point) -> Point {
        if self.displays.is_empty() {
            return Point::new(
                p.x.clamp(self.bounds.min_x(), (self.bounds.max_x() - 1.0).max(self.bounds.min_x())),
                p.y.clamp(self.bounds.min_y(), (self.bounds.max_y() - 1.0).max(self.bounds.min_y())),
            );
        }
        for d in &self.displays {
            if d.bounds.contains(p) {
                return p;
            }
        }
        let mut best = Point::new(
            p.x.clamp(self.bounds.min_x(), (self.bounds.max_x() - 1.0).max(self.bounds.min_x())),
            p.y.clamp(self.bounds.min_y(), (self.bounds.max_y() - 1.0).max(self.bounds.min_y())),
        );
        let mut best_dist = f64::INFINITY;
        for d in &self.displays {
            let cx = p.x.clamp(d.bounds.min_x(), (d.bounds.max_x() - 1.0).max(d.bounds.min_x()));
            let cy = p.y.clamp(d.bounds.min_y(), (d.bounds.max_y() - 1.0).max(d.bounds.min_y()));
            let dist = (p.x - cx).powi(2) + (p.y - cy).powi(2);
            if dist < best_dist {
                best_dist = dist;
                best = Point::new(cx, cy);
            }
        }
        best
    }

    /// Map `(side, y_norm)` to logical coordinates inset safely inward by `inset_px`.
    pub fn warp_point(&self, side: Side, y_norm: f32, inset_px: f64) -> Point {
        let t = (y_norm as f64).clamp(0.0, 1.0);
        let inset_x = inset_px.min((self.bounds.width - 1.0).max(0.0) / 2.0);
        let x = match side {
            Side::Left => self.bounds.min_x() + inset_x,
            Side::Right => self.bounds.max_x() - 1.0 - inset_x,
        };
        let y = self.bounds.min_y() + t * (self.bounds.height - 1.0).max(0.0);
        self.clamp(Point::new(x, y))
    }

    /// Check if `point` is at `side` (within `tol_px`) while strictly moving
    /// toward `side` (rejecting pure vertical motion where `dx == 0.0`),
    /// returning the normalized `0.0..=1.0` vertical coordinate.
    pub fn hit_edge(&self, point: Point, dx: f64, side: Side, tol_px: f64) -> Option<f32> {
        let tol = tol_px.max(0.0);
        let hit = match side {
            Side::Left => dx < 0.0 && point.x <= self.bounds.min_x() + tol,
            Side::Right => dx > 0.0 && point.x >= self.bounds.max_x() - 1.0 - tol,
        };
        if !hit {
            return None;
        }
        let denom = (self.bounds.height - 1.0).max(1.0);
        let y = ((point.y - self.bounds.min_y()) / denom).clamp(0.0, 1.0) as f32;
        Some(y)
    }

    /// Check whether a candidate point crossed strictly past `side`.
    pub fn crossed_edge(&self, candidate: Point, side: Side) -> Option<f32> {
        let crossed = match side {
            Side::Left => candidate.x < self.bounds.min_x(),
            Side::Right => candidate.x > self.bounds.max_x() - 1.0,
        };
        if !crossed {
            return None;
        }
        let denom = (self.bounds.height - 1.0).max(1.0);
        let y = ((candidate.y - self.bounds.min_y()) / denom).clamp(0.0, 1.0) as f32;
        Some(y)
    }

    /// Center of the primary display: safe hidden anchor while controlling a remote peer.
    pub fn safe_anchor(&self) -> Point {
        let rect = self.displays.iter().find(|d| d.is_primary).map(|d| d.bounds).unwrap_or(self.bounds);
        Point::new(rect.min_x() + rect.width / 2.0, rect.min_y() + rect.height / 2.0)
    }
}

/// Read the current macOS logical cursor position via CoreGraphics.
pub fn cursor_position() -> Result<Point, String> {
    unsafe {
        let ev = ffi::CfOwned::from_raw(ffi::CGEventCreate(ptr::null_mut()))
            .ok_or_else(|| "CGEventCreate(NULL) returned null".to_string())?;
        let loc = ffi::CGEventGetLocation(ev.as_ptr());
        Ok(Point::new(loc.x, loc.y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_hit_and_warp_handle_negative_multidisplay_coords() {
        let vd = VirtualDesktop::from_displays(vec![
            Display { id: 2, bounds: Rect::new(-1920.0, 0.0, 1920.0, 1080.0), scale: 1.0, is_primary: false },
            Display { id: 1, bounds: Rect::new(0.0, 0.0, 1728.0, 1117.0), scale: 2.0, is_primary: true },
        ]);

        // Left edge is at x = -1920
        let left_hit = vd.hit_edge(Point::new(-1919.0, 558.0), -2.0, Side::Left, 2.0);
        assert!(left_hit.is_some());
        assert!(vd.hit_edge(Point::new(-1919.0, 558.0), 2.0, Side::Left, 2.0).is_none());

        // Right edge is at x = 1727
        let right_hit = vd.hit_edge(Point::new(1727.0, 558.0), 1.0, Side::Right, 2.0);
        assert!(right_hit.is_some());

        // Pure vertical movement (dx == 0) near an edge MUST NOT trigger a switch!
        assert!(vd.hit_edge(Point::new(-1919.0, 558.0), 0.0, Side::Left, 2.0).is_none());
        assert!(vd.hit_edge(Point::new(1727.0, 558.0), 0.0, Side::Right, 2.0).is_none());

        // Internal monitor seam (x=0 between [-1920, 0) and [0, 1728)): +1pt steps cross cleanly!
        let mut p = Point::new(-1.0, 500.0);
        p = vd.clamp(Point::new(p.x + 1.0, p.y));
        assert!((p.x - 0.0).abs() < 1e-6);
        p = vd.clamp(Point::new(p.x + 1.0, p.y));
        assert!((p.x - 1.0).abs() < 1e-6);
        // And stepping back left crosses 0 -> -1 cleanly
        p = vd.clamp(Point::new(p.x - 2.0, p.y));
        assert!((p.x - (-1.0)).abs() < 1e-6);

        // Warp inset stays safely away from outer edge
        let wp = vd.warp_point(Side::Right, 0.5, 12.0);
        assert!((wp.x - 1715.0).abs() < 1e-6);

        // Anchor centers on primary display
        let anchor = vd.safe_anchor();
        assert!((anchor.x - 864.0).abs() < 1e-6);
    }

    #[test]
    fn live_display_topology_and_cursor_succeed() {
        let vd = VirtualDesktop::query().expect("should query at least one macOS display");
        assert!(!vd.displays.is_empty());
        assert!(vd.displays.iter().any(|d| d.is_primary));
        let p = cursor_position().expect("should read cursor position");
        assert!(p.x.is_finite() && p.y.is_finite());
    }
}
