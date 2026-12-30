//! The mouse pointer on a screen without a graphics driver.
//!
//! There is no hardware cursor plane there and no host that draws one, so
//! frescod puts the arrow into the pixels it writes. The composed frame never
//! holds it: what was under the arrow is read back from that frame, and every
//! pixel of the screen is written once per present, so the arrow never blinks.

/// Half-open `[x0, y0, x1, y1)`, as `compute_blit_rect` gives.
pub type Rect = [u32; 4];

/// The arrow's outline in points, its tip at the origin.
const ARROW: [(f32, f32); 7] =
    [(0.0, 0.0), (0.0, 16.0), (3.7, 12.6), (6.2, 18.3), (8.8, 17.2), (6.3, 11.6), (11.3, 11.4)];
/// The white edge around it, in points: it shows on dark and on light.
const EDGE: f32 = 1.2;
const INK: [f32; 3] = [18.0, 24.0, 28.0];
/// Samples per pixel along each axis.
const SAMPLES: u32 = 4;

fn inside(x: f32, y: f32) -> bool {
    let mut odd = false;
    let mut j = ARROW.len() - 1;
    for i in 0..ARROW.len() {
        let ((xi, yi), (xj, yj)) = (ARROW[i], ARROW[j]);
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            odd = !odd;
        }
        j = i;
    }
    odd
}

fn near_edge(x: f32, y: f32) -> bool {
    let mut j = ARROW.len() - 1;
    for i in 0..ARROW.len() {
        let ((xi, yi), (xj, yj)) = (ARROW[i], ARROW[j]);
        let (dx, dy) = (xj - xi, yj - yi);
        let t = (((x - xi) * dx + (y - yi) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
        let (ex, ey) = (x - xi - t * dx, y - yi - t * dy);
        if ex * ex + ey * ey <= EDGE * EDGE {
            return true;
        }
        j = i;
    }
    false
}

/// The arrow at one scale: colour and coverage per pixel.
struct Sprite {
    scale_milli: u32,
    /// Pixels from the image's corner to the arrow's tip, both ways.
    hot: i32,
    w: i32,
    h: i32,
    /// `[r, g, b]` times coverage, and coverage, 0 to 1.
    px: Vec<[f32; 4]>,
}

impl Sprite {
    fn new(scale_milli: u32) -> Self {
        let scale_milli = scale_milli.clamp(500, 4000);
        let s = scale_milli as f32 / 1000.0;
        let hot = (EDGE * s).ceil() as i32;
        let extent = |of: fn(&(f32, f32)) -> f32| {
            hot + ((ARROW.iter().map(of).fold(0.0, f32::max) + EDGE) * s).ceil() as i32
        };
        let (w, h) = (extent(|p| p.0), extent(|p| p.1));
        let mut px = Vec::with_capacity((w * h) as usize);
        let share = 1.0 / (SAMPLES * SAMPLES) as f32;
        for y in 0..h {
            for x in 0..w {
                let mut c = [0.0f32; 4];
                for i in 0..SAMPLES * SAMPLES {
                    let at = |v: i32, n: u32| ((v - hot) as f32 + (n as f32 + 0.5) / SAMPLES as f32) / s;
                    let (sx, sy) = (at(x, i % SAMPLES), at(y, i / SAMPLES));
                    let colour = if inside(sx, sy) {
                        INK
                    } else if near_edge(sx, sy) {
                        [255.0; 3]
                    } else {
                        continue;
                    };
                    for (sum, v) in c.iter_mut().zip(colour) {
                        *sum += v * share;
                    }
                    c[3] += share;
                }
                px.push(c);
            }
        }
        Sprite { scale_milli, hot, w, h, px }
    }

    /// Where it falls with its tip at `at`, cut to the screen. `None`: nowhere on it.
    fn rect(&self, at: (f32, f32), dw: u32, dh: u32) -> Option<Rect> {
        let (x, y) = self.corner(at);
        let cut = |v: i32, max: u32| v.clamp(0, max.min(i32::MAX as u32) as i32) as u32;
        let r = [cut(x, dw), cut(y, dh), cut(x.saturating_add(self.w), dw), cut(y.saturating_add(self.h), dh)];
        (r[0] < r[2] && r[1] < r[3]).then_some(r)
    }

    fn corner(&self, at: (f32, f32)) -> (i32, i32) {
        ((at.0.floor() as i32).saturating_sub(self.hot), (at.1.floor() as i32).saturating_sub(self.hot))
    }

    /// `under` (`0xAARRGGBB`) with the arrow's pixel for screen point `(x, y)` on it.
    fn over(&self, at: (f32, f32), x: u32, y: u32, under: u32) -> u32 {
        let (cx, cy) = self.corner(at);
        let (sx, sy) = (x as i32 - cx, y as i32 - cy);
        if !(0..self.w).contains(&sx) || !(0..self.h).contains(&sy) {
            return under;
        }
        let Some(c) = self.px.get((sy * self.w + sx) as usize) else { return under };
        let mix = |shift: u32, i: usize| {
            let below = ((under >> shift) & 0xff) as f32;
            ((c[i] + below * (1.0 - c[3])).round().clamp(0.0, 255.0) as u32) << shift
        };
        0xff00_0000 | mix(16, 0) | mix(8, 1) | mix(0, 2)
    }
}

/// `r` without `hole`: at most four rectangles.
fn without(r: Rect, hole: Rect) -> impl Iterator<Item = Rect> {
    let h = [hole[0].clamp(r[0], r[2]), hole[1].clamp(r[1], r[3]), hole[2].clamp(r[0], r[2]), hole[3].clamp(r[1], r[3])];
    let parts = if h[0] < h[2] && h[1] < h[3] {
        [[r[0], r[1], r[2], h[1]], [r[0], h[1], h[0], h[3]], [h[2], h[1], r[2], h[3]], [r[0], h[3], r[2], r[3]]]
    } else {
        [r, [0; 4], [0; 4], [0; 4]]
    };
    parts.into_iter().filter(|p| p[0] < p[2] && p[1] < p[3])
}

fn meet(a: Rect, b: Rect) -> bool {
    a[0].max(b[0]) < a[2].min(b[2]) && a[1].max(b[1]) < a[3].min(b[3])
}

/// What the pixels go to.
pub trait Screen {
    /// The part `r` of a frame as large as the screen.
    fn frame(&mut self, frame: &[u32], r: Rect);
    /// An image `w` pixels wide, its corner at `at`.
    fn image(&mut self, px: &[u32], w: u32, at: (u32, u32));
}

/// Puts the composed frame on the screen with the arrow over it.
pub struct Pointer {
    sprite: Sprite,
    /// Where the arrow is on the screen now.
    drawn: Option<((f32, f32), Rect)>,
}

impl Pointer {
    pub fn new() -> Self {
        Pointer { sprite: Sprite::new(1000), drawn: None }
    }

    /// Write `damage` of `frame` (`dw` x `dh`) and the arrow at `at` (its tip in
    /// device pixels; `None`: no arrow).
    pub fn present(
        &mut self,
        screen: &mut impl Screen,
        frame: &[u32],
        (dw, dh): (u32, u32),
        damage: Option<Rect>,
        at: Option<(f32, f32)>,
        scale_milli: u32,
    ) {
        if scale_milli.clamp(500, 4000) != self.sprite.scale_milli {
            self.sprite = Sprite::new(scale_milli);
        }
        let next = at.and_then(|at| self.sprite.rect(at, dw, dh).map(|r| (at, r)));
        let moved = next != self.drawn;
        let left = self.drawn.filter(|_| moved).map(|(_, r)| r);
        let hole = next.map_or([0; 4], |(_, r)| r);
        for r in damage.into_iter().chain(left) {
            for part in without(r, hole) {
                screen.frame(frame, part);
            }
        }
        if let Some((at, r)) = next.filter(|(_, r)| moved || damage.is_some_and(|d| meet(d, *r))) {
            let patch: Vec<u32> = (r[1]..r[3])
                .flat_map(|y| (r[0]..r[2]).map(move |x| (x, y)))
                .map(|(x, y)| {
                    let under = frame.get(y as usize * dw as usize + x as usize).copied().unwrap_or(0);
                    self.sprite.over(at, x, y, under)
                })
                .collect();
            screen.image(&patch, r[2] - r[0], (r[0], r[1]));
        }
        self.drawn = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 60;
    const H: u32 = 50;

    /// A screen that counts how often each pixel is written in one present.
    struct Fake {
        px: Vec<u32>,
        writes: Vec<u32>,
    }

    impl Screen for Fake {
        fn frame(&mut self, frame: &[u32], r: Rect) {
            for (x, y) in (r[1]..r[3]).flat_map(|y| (r[0]..r[2]).map(move |x| (x, y))) {
                let i = (y * W + x) as usize;
                self.px[i] = frame[i];
                self.writes[i] += 1;
            }
        }
        fn image(&mut self, px: &[u32], w: u32, (x0, y0): (u32, u32)) {
            for (n, &p) in px.iter().enumerate() {
                let i = ((y0 + n as u32 / w) * W + x0 + n as u32 % w) as usize;
                self.px[i] = p;
                self.writes[i] += 1;
            }
        }
    }

    /// What the screen must hold: the frame with the arrow over it, and nothing else.
    fn wanted(frame: &[u32], at: Option<(f32, f32)>, scale: u32) -> Vec<u32> {
        let s = Sprite::new(scale);
        frame
            .iter()
            .enumerate()
            .map(|(i, &p)| at.map_or(p, |at| s.over(at, i as u32 % W, i as u32 / W, p)))
            .collect()
    }

    fn frame(seed: u32) -> Vec<u32> {
        (0..W * H).map(|i| 0xff00_0000 | i.wrapping_mul(seed).wrapping_add(seed) & 0xff_ffff).collect()
    }

    #[test]
    fn every_present_leaves_the_frame_with_one_arrow_and_writes_no_pixel_twice() {
        let mut p = Pointer::new();
        let mut fb = Fake { px: vec![0; (W * H) as usize], writes: Vec::new() };
        let mut f = frame(7);
        let steps: [(Option<Rect>, Option<(f32, f32)>, u32); 10] = [
            (Some([0, 0, W, H]), None, 1000),                      // the first frame, before a mouse moved
            (None, Some((20.5, 10.0)), 1000),                     // the mouse moves
            (None, Some((23.0, 12.0)), 1000),                     // onto part of where it was
            (Some([15, 5, 30, 20]), Some((23.0, 12.0)), 1000),    // something changes under it
            (Some([0, 40, 10, 50]), Some((23.0, 12.0)), 1000),    // and beside it
            (Some([10, 10, 50, 45]), Some((40.0, 30.0)), 1000),   // both at once
            (None, Some((59.0, 49.0)), 1000),                     // the far corner
            (None, Some((0.0, 0.0)), 2000),                       // the near one, larger
            (None, Some((-90.0, 500.0)), 1000),                   // off the screen
            (None, None, 1000),
        ];
        for (n, (damage, at, scale)) in steps.into_iter().enumerate() {
            if let Some(d) = damage {
                let new = frame(11 + n as u32);
                for (x, y) in (d[1]..d[3]).flat_map(|y| (d[0]..d[2]).map(move |x| (x, y))) {
                    f[(y * W + x) as usize] = new[(y * W + x) as usize];
                }
            }
            fb.writes = vec![0; (W * H) as usize];
            p.present(&mut fb, &f, (W, H), damage, at, scale);
            assert!(fb.px == wanted(&f, at, scale), "step {n}");
            // Two damaged parts may overlap where the arrow left: never under the arrow.
            if damage.is_none() {
                assert!(fb.writes.iter().all(|&w| w <= 1), "step {n}: a pixel written twice");
            }
        }
    }

    #[test]
    fn nothing_is_written_when_nothing_changed() {
        let mut p = Pointer::new();
        let f = frame(3);
        let mut fb = Fake { px: f.clone(), writes: vec![0; (W * H) as usize] };
        p.present(&mut fb, &f, (W, H), None, Some((9.0, 9.0)), 1000);
        assert!(fb.writes.iter().any(|&w| w > 0));
        fb.writes.fill(0);
        p.present(&mut fb, &f, (W, H), None, Some((9.0, 9.0)), 1000);
        assert!(fb.writes.iter().all(|&w| w == 0));
    }

    #[test]
    fn the_arrow_shows_on_black_and_on_white_with_its_tip_where_it_points() {
        let s = Sprite::new(1000);
        for under in [0xff00_0000u32, 0xffff_ffff] {
            let at = (20.0, 20.0);
            let differs = (0..W * H).filter(|i| s.over(at, i % W, i / W, under) != under).count();
            assert!(differs > 60, "{differs} pixels on {under:x}");
        }
        assert_ne!(s.over((20.0, 20.0), 20, 21, 0xffff_ffff), 0xffff_ffff);
        assert_eq!(s.over((20.0, 20.0), 17, 20, 0xffff_ffff), 0xffff_ffff);
        assert_eq!(s.over((20.0, 20.0), 20, 17, 0), 0);
    }
}
