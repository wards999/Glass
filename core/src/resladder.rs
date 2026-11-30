//! Auto resolution (SPEC §5e, Round 2 item 2): a ladder of lower sizes in
//! the session's locked shape, stepped by rate control **after** the frame
//! rate and bitrate. A step down happens only when the viewer's bitrate
//! limit stays below what the current size needs; a step back up only when
//! the limit has room for the bigger size with half again to spare, for
//! longer (hysteresis, so it doesn't flap). Native is the default; the
//! viewer opts in (`CAP_AUTO_RES`).
//!
//! The host renders at the rung's size (Windows: the virtual display
//! resized; text drawn crisply at that size, not shrunk), and the viewer
//! scales it up. ½ is an exact 2× on the viewer.

/// Rungs, percent of the full size (each side).
pub const RUNGS: [u32; 3] = [100, 75, 50];
/// Bits per pixel the picture needs (at the frame rate sent): about what
/// HEVC needs for desktop content that moves.
pub const BITS_PER_PIXEL: f64 = 0.05;
/// How long the limit must stay short before a step down (µs).
pub const DOWN_AFTER_US: u64 = 3_000_000;
/// How long it must have room before a step up (µs).
pub const UP_AFTER_US: u64 = 10_000_000;
/// The room wanted for a step up (× what the bigger size needs).
pub const UP_ROOM: f64 = 1.5;

/// The rung's size: even, at least 640×360.
pub fn rung_size(w: u32, h: u32, rung: usize) -> (u32, u32) {
    let p = RUNGS[rung.min(RUNGS.len() - 1)];
    (((w * p / 100) & !1).max(640), ((h * p / 100) & !1).max(360))
}

/// What a size needs (bits/s) at `fps`.
pub fn needs_bps(w: u32, h: u32, fps: u32) -> f64 {
    w as f64 * h as f64 * fps as f64 * BITS_PER_PIXEL
}

pub struct ResLadder {
    rung: usize,
    short_since: Option<u64>,
    room_since: Option<u64>,
}

impl ResLadder {
    pub fn new(rung: usize) -> Self {
        Self {
            rung: rung.min(RUNGS.len() - 1),
            short_since: None,
            room_since: None,
        }
    }

    pub fn rung(&self) -> usize {
        self.rung
    }

    /// Once per rate-control tick: the viewer's limit (bits/s, 0 none), the
    /// full size and the frame rate being sent. `Some(rung)` when it steps.
    pub fn tick(
        &mut self,
        now_us: u64,
        limit_bps: f64,
        full: (u32, u32),
        fps: u32,
    ) -> Option<usize> {
        let need = |r: usize| {
            let (w, h) = rung_size(full.0, full.1, r);
            needs_bps(w, h, fps)
        };
        let limited = limit_bps > 0.0;
        let short = limited && self.rung + 1 < RUNGS.len() && limit_bps < need(self.rung);
        let room = self.rung > 0 && (!limited || limit_bps > need(self.rung - 1) * UP_ROOM);
        if !short {
            self.short_since = None;
        } else if self.short_since.is_none() {
            self.short_since = Some(now_us);
        }
        if !room {
            self.room_since = None;
        } else if self.room_since.is_none() {
            self.room_since = Some(now_us);
        }
        let since = |t: Option<u64>| t.map_or(0, |t| now_us.saturating_sub(t));
        if short && since(self.short_since) >= DOWN_AFTER_US {
            self.rung += 1;
        } else if room && since(self.room_since) >= UP_AFTER_US {
            self.rung -= 1;
        } else {
            return None;
        }
        self.short_since = None;
        self.room_since = None;
        Some(self.rung)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: (u32, u32) = (2560, 1440);

    fn run(l: &mut ResLadder, from: u64, secs: u64, bps: f64) -> Vec<(u64, usize)> {
        let mut out = Vec::new();
        for t in (from..from + secs * 1_000_000).step_by(100_000) {
            if let Some(r) = l.tick(t, bps, FULL, 60) {
                out.push((t, r));
            }
        }
        out
    }

    #[test]
    fn rungs_keep_the_shape_and_are_even() {
        assert_eq!(rung_size(2560, 1440, 0), (2560, 1440));
        assert_eq!(rung_size(2560, 1440, 1), (1920, 1080));
        assert_eq!(rung_size(2560, 1440, 2), (1280, 720));
        assert_eq!(rung_size(1470, 956, 1), (1102, 716));
        assert_eq!(rung_size(1000, 600, 2), (640, 360));
    }

    #[test]
    fn plenty_of_room_stays_native() {
        let mut l = ResLadder::new(0);
        assert!(run(&mut l, 0, 30, 40e6).is_empty());
        assert!(run(&mut l, 30_000_000, 30, 0.0).is_empty());
    }

    #[test]
    fn a_short_link_steps_down_after_a_while_then_back_up() {
        let mut l = ResLadder::new(0);
        // 2560×1440×60 needs ~11 Mbps; 8 isn't enough.
        let s = run(&mut l, 0, 5, 8e6);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].1, 1);
        assert!(s[0].0 >= DOWN_AFTER_US);
        // 1920×1080 needs ~6.2 Mbps: 8 holds there.
        assert!(run(&mut l, 5_000_000, 20, 8e6).is_empty());
        // Room for 2560×1440 with half again (>16.6 Mbps), for 10 s: up.
        let s = run(&mut l, 25_000_000, 12, 20e6);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].1, 0);
    }

    #[test]
    fn a_dip_shorter_than_the_wait_does_nothing() {
        let mut l = ResLadder::new(0);
        assert!(run(&mut l, 0, 2, 5e6).is_empty());
        assert!(run(&mut l, 2_000_000, 2, 40e6).is_empty());
        assert!(run(&mut l, 4_000_000, 2, 5e6).is_empty());
    }
}
