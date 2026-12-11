//! Where the host's screen changes (m5-test145), from the capture's own
//! changed rectangles (Desktop Duplication's dirty and move rects): for the
//! host's results ("what keeps redrawing?") and for the GPU keep-awake,
//! which counts a frame as use by how much of the screen it changed rather
//! than by its encoded size. QUIETPC, 2026-12-11: four quiet sessions with
//! no input changed ~8 times a second in frames of 22-41 KB, over the
//! 20 KB rule, so the card never idled, and the results couldn't say what
//! was changing.

/// A rectangle in screen pixels (right and bottom exclusive).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

impl Rect {
    pub fn area(&self) -> u64 {
        (self.r - self.l).max(0) as u64 * (self.b - self.t).max(0) as u64
    }
    /// `o` lies wholly inside this one.
    pub fn contains(&self, o: &Rect) -> bool {
        o.l >= self.l && o.t >= self.t && o.r <= self.r && o.b <= self.b
    }
    fn union(&self, o: &Rect) -> Rect {
        Rect {
            l: self.l.min(o.l),
            t: self.t.min(o.t),
            r: self.r.max(o.r),
            b: self.b.max(o.b),
        }
    }
}

/// One frame's change: the area of its rectangles (overlaps counted twice:
/// Windows rarely overlaps them) and their bounding box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub area: u64,
    pub bbox: Rect,
    /// The area outside the taskbar (m5-test148): what the GPU keep-awake
    /// counts. Tray meters (the user's CPU and GPU %) redraw part of the
    /// taskbar every second, some of it over 0.5 % of the screen.
    pub outside: u64,
}

impl Change {
    pub fn add(&mut self, r: Rect) {
        self.add_except(r, None);
    }

    /// [`Change::add`], where a rectangle wholly inside `skip` (the
    /// taskbar) isn't counted in [`Change::outside`].
    pub fn add_except(&mut self, r: Rect, skip: Option<Rect>) {
        let a = r.area();
        if a == 0 {
            return;
        }
        if !skip.is_some_and(|s| s.contains(&r)) {
            self.outside += a;
        }
        self.bbox = if self.area == 0 {
            r
        } else {
            self.bbox.union(&r)
        };
        self.area += a;
    }
}

/// A frame changing at least `permille` thousandths of the screen counts
/// as use (setting `awakearea`; 0: the rule is off).
pub fn counts_as_use(c: &Change, screen: (u32, u32), permille: u32) -> bool {
    permille > 0 && c.outside * 1000 >= screen.0 as u64 * screen.1 as u64 * permille as u64
}

/// Under this many thousandths of the screen a change is "small" (a caret,
/// a tray icon, a clock).
const SMALL_PERMILLE: u64 = 10;

const REGIONS: [&str; 9] = [
    "top left",
    "top",
    "top right",
    "left",
    "middle",
    "right",
    "bottom left",
    "bottom",
    "bottom right",
];

/// A session's changes, for the results (no allocation).
#[derive(Debug, Default)]
pub struct ChangeStats {
    frames: u64,
    /// Share of the screen: under 0.1 %, 0.1-1 %, 1-10 %, 10 % or more.
    buckets: [u64; 4],
    /// Bounding box of all the small changes.
    small_box: Option<Rect>,
    /// Frames by where their change's centre is (3 x 3).
    regions: [u64; 9],
    /// Frames the keep-awake counted as use by area.
    pub used: u64,
    /// The large changes' (1 % or more) commonest boxes and how often
    /// (m5-test146: with Glass's window minimised, QUIETPC still redrew
    /// 10 % or more ~0.7 times a second, and the line couldn't say where).
    large: [(Rect, u64); 4],
}

impl ChangeStats {
    pub fn note(&mut self, c: &Change, screen: (u32, u32)) {
        let total = (screen.0 as u64 * screen.1 as u64).max(1);
        if c.area == 0 {
            return;
        }
        self.frames += 1;
        let pm10k = c.area * 10_000 / total;
        self.buckets[match pm10k {
            0..=9 => 0,
            10..=99 => 1,
            100..=999 => 2,
            _ => 3,
        }] += 1;
        if c.area * 1000 < total * SMALL_PERMILLE {
            self.small_box = Some(match self.small_box {
                None => c.bbox,
                Some(b) => b.union(&c.bbox),
            });
        }
        if c.area * 1000 >= total * SMALL_PERMILLE {
            if let Some(slot) = self.large.iter_mut().find(|(r, n)| *n > 0 && *r == c.bbox) {
                slot.1 += 1;
            } else {
                // A new box takes the least seen slot.
                let slot = self.large.iter_mut().min_by_key(|(_, n)| *n).unwrap();
                *slot = (c.bbox, 1);
            }
        }
        let cx = ((c.bbox.l + c.bbox.r) / 2).clamp(0, screen.0.max(1) as i32 - 1) as u64;
        let cy = ((c.bbox.t + c.bbox.b) / 2).clamp(0, screen.1.max(1) as i32 - 1) as u64;
        let col = (cx * 3 / screen.0.max(1) as u64).min(2);
        let row = (cy * 3 / screen.1.max(1) as u64).min(2);
        self.regions[(row * 3 + col) as usize] += 1;
    }

    /// The results line (`None`: no changed rectangles were reported, as with
    /// Windows.Graphics.Capture or the test scene).
    pub fn line(&self, secs: f64) -> Option<String> {
        if self.frames == 0 {
            return None;
        }
        let b = &self.buckets;
        let mut s = format!(
            "  screen changes (m5-test146): {} ({:.1}/s) | share of the screen: under 0.1% {}, 0.1-1% {}, 1-10% {}, 10% or more {}",
            self.frames,
            self.frames as f64 / secs.max(0.001),
            b[0],
            b[1],
            b[2],
            b[3]
        );
        if let Some(r) = self.small_box {
            s += &format!(
                " | small ones (under 1%) all within x {}-{}, y {}-{} ({}x{} px)",
                r.l,
                r.r,
                r.t,
                r.b,
                r.r - r.l,
                r.b - r.t
            );
        }
        let mut large: Vec<&(Rect, u64)> = self.large.iter().filter(|l| l.1 > 0).collect();
        large.sort_by_key(|l| std::cmp::Reverse(l.1));
        if !large.is_empty() {
            s += " | large ones (1% or more), commonest boxes:";
            for (r, n) in large.into_iter().take(3) {
                s += &format!(
                    " x {}-{}, y {}-{} ({}x{} px) {} times;",
                    r.l,
                    r.r,
                    r.t,
                    r.b,
                    r.r - r.l,
                    r.b - r.t,
                    n
                );
            }
            s.pop();
        }
        let (i, n) = self
            .regions
            .iter()
            .enumerate()
            .max_by_key(|(_, n)| **n)
            .unwrap();
        s += &format!(
            " | mostly {} ({}%) | counted as use by the GPU keep-awake: {}",
            REGIONS[i],
            n * 100 / self.frames,
            self.used
        );
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: i32, t: i32, w: i32, h: i32) -> Rect {
        Rect {
            l,
            t,
            r: l + w,
            b: t + h,
        }
    }

    #[test]
    fn a_tray_icon_is_small_and_not_use() {
        let screen = (2560, 1440);
        let mut st = ChangeStats::default();
        for _ in 0..80 {
            let mut c = Change::default();
            c.add(rect(2400, 1400, 24, 24));
            c.add(rect(2440, 1404, 16, 16));
            assert!(!counts_as_use(&c, screen, 5));
            st.note(&c, screen);
        }
        let line = st.line(10.0).unwrap();
        assert!(line.contains("80 (8.0/s)"), "{line}");
        assert!(line.contains("under 0.1% 80"), "{line}");
        assert!(line.contains("x 2400-2456, y 1400-1424"), "{line}");
        assert!(line.contains("mostly bottom right (100%)"), "{line}");
    }

    /// The notification area redrawn whole (a tray meter): over 0.5 % of
    /// the screen, but inside the taskbar, so not use; the same on the
    /// desktop is.
    #[test]
    fn the_taskbar_is_not_use() {
        let screen = (2560, 1440);
        let taskbar = Some(rect(0, 1392, 2560, 48));
        let mut c = Change::default();
        c.add_except(rect(1900, 1392, 500, 48), taskbar);
        assert!(c.area * 1000 > 2560 * 1440 * 5);
        assert!(!counts_as_use(&c, screen, 5));
        let mut d = Change::default();
        d.add_except(rect(1900, 600, 500, 48), taskbar);
        assert!(counts_as_use(&d, screen, 5));
    }

    #[test]
    fn a_video_window_is_use() {
        let screen = (2560, 1440);
        let mut c = Change::default();
        c.add(rect(800, 400, 640, 360));
        assert!(counts_as_use(&c, screen, 5));
        assert!(!counts_as_use(&c, screen, 0));
        let mut st = ChangeStats::default();
        st.note(&c, screen);
        st.note(&c, screen);
        let line = st.line(1.0).unwrap();
        assert!(line.contains("1-10% 2"), "{line}");
        assert!(
            line.contains("commonest boxes: x 800-1440, y 400-760 (640x360 px) 2 times"),
            "{line}"
        );
        assert!(ChangeStats::default().line(1.0).is_none());
    }
}
