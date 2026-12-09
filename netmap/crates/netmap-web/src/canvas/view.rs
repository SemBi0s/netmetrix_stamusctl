//! World ↔ screen transform for the graph canvas: fit, pan and
//! zoom-about-cursor. Pure: no web-sys.
//!
//! Layout coordinates are unnormalised (thousands of units across), so the
//! zoom shown to the user and its 0.1×–8× limits are relative to the
//! fit-to-view scale (`base`), not to raw world units.

pub const MIN_ZOOM: f64 = 0.1;
pub const MAX_ZOOM: f64 = 8.0;
/// Screen padding kept around the graph by [`View::fit`], in CSS pixels.
pub const FIT_PADDING: f64 = 40.0;

/// Axis-aligned bounds of a set of world points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Bounds {
    /// Bounds of interleaved `[x0, y0, x1, y1, …]` coordinates, ignoring
    /// non-finite values; `None` when there is no finite point.
    pub fn of(xy: &[f32]) -> Option<Bounds> {
        let mut b: Option<Bounds> = None;
        for p in xy.as_chunks::<2>().0 {
            let (x, y) = (f64::from(p[0]), f64::from(p[1]));
            if !(x.is_finite() && y.is_finite()) {
                continue;
            }
            b = Some(match b {
                None => Bounds {
                    x0: x,
                    y0: y,
                    x1: x,
                    y1: y,
                },
                Some(b) => Bounds {
                    x0: b.x0.min(x),
                    y0: b.y0.min(y),
                    x1: b.x1.max(x),
                    y1: b.y1.max(y),
                },
            });
        }
        b
    }

    pub fn width(&self) -> f64 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f64 {
        self.y1 - self.y0
    }
}

/// `screen = world * scale + (tx, ty)`, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub scale: f64,
    pub tx: f64,
    pub ty: f64,
    /// Scale at which the graph fits the canvas (zoom 1×).
    pub base: f64,
}

impl Default for View {
    fn default() -> Self {
        View {
            scale: 1.0,
            tx: 0.0,
            ty: 0.0,
            base: 1.0,
        }
    }
}

impl View {
    /// View that centres `b` in a `w`×`h` canvas with [`FIT_PADDING`].
    pub fn fit(b: Bounds, w: f64, h: f64) -> View {
        let avail_w = (w - 2.0 * FIT_PADDING).max(1.0);
        let avail_h = (h - 2.0 * FIT_PADDING).max(1.0);
        // A single point (or a line) still gets a finite scale.
        let bw = b.width().max(1.0);
        let bh = b.height().max(1.0);
        let scale = (avail_w / bw).min(avail_h / bh);
        let (cx, cy) = ((b.x0 + b.x1) / 2.0, (b.y0 + b.y1) / 2.0);
        View {
            scale,
            tx: w / 2.0 - cx * scale,
            ty: h / 2.0 - cy * scale,
            base: scale,
        }
    }

    /// Zoom relative to the fit scale.
    pub fn zoom(&self) -> f64 {
        self.scale / self.base
    }

    pub fn to_screen(&self, x: f64, y: f64) -> (f64, f64) {
        (x * self.scale + self.tx, y * self.scale + self.ty)
    }

    pub fn to_world(&self, sx: f64, sy: f64) -> (f64, f64) {
        ((sx - self.tx) / self.scale, (sy - self.ty) / self.scale)
    }

    pub fn pan(&mut self, dx: f64, dy: f64) {
        self.tx += dx;
        self.ty += dy;
    }

    /// Multiplies the zoom by `factor` (clamped to the zoom limits) keeping
    /// the world point under screen point `(sx, sy)` fixed.
    pub fn zoom_about(&mut self, sx: f64, sy: f64, factor: f64) {
        if !(factor.is_finite() && factor > 0.0) {
            return;
        }
        let (wx, wy) = self.to_world(sx, sy);
        let zoom = (self.zoom() * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.scale = zoom * self.base;
        self.tx = sx - wx * self.scale;
        self.ty = sy - wy * self.scale;
    }
}

/// Zoom factor for one wheel event (`delta_mode` 0 = pixels, 1 = lines,
/// 2 = pages). Scrolling down (positive delta) zooms out.
pub fn wheel_factor(delta_y: f64, delta_mode: u32) -> f64 {
    let px = match delta_mode {
        1 => delta_y * 16.0,
        2 => delta_y * 800.0,
        _ => delta_y,
    };
    // ~100 px of wheel (one notch) zooms by ~16 %; one event at most 2×.
    (-px * 0.0015)
        .clamp(-std::f64::consts::LN_2, std::f64::consts::LN_2)
        .exp()
}

/// Multiplier applied to node radii and edge widths (given in CSS pixels at
/// zoom 1×): grows slower than the zoom so zooming in separates nodes.
pub fn size_scale(zoom: f64) -> f64 {
    zoom.sqrt().clamp(0.4, 2.5)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9 * (1.0 + a.abs().max(b.abs()))
    }

    #[test]
    fn bounds_skip_non_finite() {
        let b = Bounds::of(&[1.0, 2.0, f32::NAN, 0.0, -3.0, 8.0, 5.0, f32::INFINITY]).unwrap();
        assert_eq!(
            b,
            Bounds {
                x0: -3.0,
                y0: 2.0,
                x1: 1.0,
                y1: 8.0
            }
        );
        assert_eq!(Bounds::of(&[]), None);
        assert_eq!(Bounds::of(&[f32::NAN, 1.0]), None);
    }

    #[test]
    fn fit_centres_and_pads() {
        // 8 000 world units wide, 4 000 high, in an 800×600 canvas.
        let b = Bounds {
            x0: -4000.0,
            y0: -2000.0,
            x1: 4000.0,
            y1: 2000.0,
        };
        let v = View::fit(b, 800.0, 600.0);
        assert!(close(v.scale, (800.0 - 2.0 * FIT_PADDING) / 8000.0));
        assert_eq!(v.base, v.scale);
        assert!(close(v.zoom(), 1.0));
        let (cx, cy) = v.to_screen(0.0, 0.0);
        assert!(close(cx, 400.0) && close(cy, 300.0));
        let (lx, _) = v.to_screen(-4000.0, 0.0);
        assert!(close(lx, FIT_PADDING));
    }

    #[test]
    fn fit_degenerate_bounds_and_tiny_canvas() {
        let p = Bounds {
            x0: 5.0,
            y0: 5.0,
            x1: 5.0,
            y1: 5.0,
        };
        let v = View::fit(p, 300.0, 200.0);
        assert!(v.scale.is_finite() && v.scale > 0.0);
        let (sx, sy) = v.to_screen(5.0, 5.0);
        assert!(close(sx, 150.0) && close(sy, 100.0));
        let v = View::fit(p, 0.0, 0.0);
        assert!(v.scale.is_finite() && v.scale > 0.0);
    }

    #[test]
    fn world_screen_roundtrip() {
        let v = View {
            scale: 0.37,
            tx: -12.0,
            ty: 99.5,
            base: 0.2,
        };
        let (sx, sy) = v.to_screen(1234.5, -77.0);
        let (x, y) = v.to_world(sx, sy);
        assert!(close(x, 1234.5) && close(y, -77.0));
    }

    #[test]
    fn zoom_keeps_point_under_cursor() {
        let mut v = View {
            scale: 0.1,
            tx: 400.0,
            ty: 300.0,
            base: 0.1,
        };
        let before = v.to_world(123.0, 456.0);
        v.zoom_about(123.0, 456.0, 2.5);
        assert!(close(v.zoom(), 2.5));
        let after = v.to_world(123.0, 456.0);
        assert!(close(before.0, after.0) && close(before.1, after.1));
    }

    #[test]
    fn zoom_is_clamped_between_limits() {
        let mut v = View {
            scale: 0.1,
            tx: 0.0,
            ty: 0.0,
            base: 0.1,
        };
        let anchor = v.to_world(50.0, 60.0);
        v.zoom_about(50.0, 60.0, 1000.0);
        assert!(close(v.zoom(), MAX_ZOOM));
        let a2 = v.to_world(50.0, 60.0);
        assert!(close(anchor.0, a2.0) && close(anchor.1, a2.1));
        v.zoom_about(50.0, 60.0, 1e-9);
        assert!(close(v.zoom(), MIN_ZOOM));
        v.zoom_about(50.0, 60.0, f64::NAN);
        assert!(close(v.zoom(), MIN_ZOOM), "NaN factor is ignored");
    }

    #[test]
    fn pan_translates() {
        let mut v = View::default();
        v.pan(10.0, -5.0);
        assert_eq!(v.to_screen(0.0, 0.0), (10.0, -5.0));
    }

    #[test]
    fn wheel_direction_and_modes() {
        assert!(wheel_factor(100.0, 0) < 1.0, "scroll down zooms out");
        assert!(wheel_factor(-100.0, 0) > 1.0);
        assert_eq!(wheel_factor(0.0, 0), 1.0);
        // One line ≈ 16 px, one page ≈ 800 px.
        assert!(close(wheel_factor(3.0, 1), wheel_factor(48.0, 0)));
        // A huge flick is bounded.
        assert!(wheel_factor(-1e6, 0) <= 2.0 && wheel_factor(1e6, 0) >= 0.5);
        assert!(close(wheel_factor(-40.0, 0) * wheel_factor(40.0, 0), 1.0));
    }

    #[test]
    fn size_scale_grows_slower_than_zoom() {
        assert!(close(size_scale(1.0), 1.0));
        assert!(size_scale(4.0) > 1.0 && size_scale(4.0) < 4.0);
        assert!(size_scale(0.25) < 1.0 && size_scale(0.25) > 0.25);
        assert!(size_scale(MAX_ZOOM) <= 3.0 && size_scale(MIN_ZOOM) >= 0.3);
    }
}
